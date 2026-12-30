# nod — Nix Configuration Layer Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed. Nix behaviour
> described here is not yet live-tested, except where measurements are cited.
> **Date:** 2026-12-30
> **Related:** [ADR-094](../adr/094-intent-based-configuration-layer.md)
> (proposed),
> [product plan](../architecture/product-plan.md),
> [user journeys](../architecture/user-journeys.md),
> [Nix augmentation planning](../architecture/nix-augmentation.md),
> [ADR-006](../adr/006-unified-target-selection.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [ADR-018](../adr/018-pluggable-secrets-management.md),
> [ADR-042](../adr/042-configuration-surface.md),
> [ADR-047](../adr/047-machine-interface-contract.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [fleet static analysis](fleet-static-analysis.spec.md),
> [Nix update automation](nix-update-automation.spec.md),
> [device images and profiles](device-images-and-profiles.spec.md).

## Context and motivation

People should be able to use what Nix offers without writing Nix code, and be
able to move to Nix code at any time without starting over. Beginners get a safe
way in, experts save routine work, and teams can review changes in plain
language.

## Relationship to existing capabilities and specifications

- Uses existing evaluation, plan, diff, rollout and rollback. It creates
  configuration changes, not a second deployment path.
- Flake inputs keep using the existing update path (ADR-014).
- Secret values stay with the configured secret backends (ADR-018).
- Service declarations for DNS, login and similar external systems keep using
  integrations.
- Fleet static analysis stays read-only; its findings can appear in previews.

## Goals and non-goals

### Goals

1. Cover every part of Nix that exposes typed values, through open surface
   descriptors.
2. Work with existing configurations as they are, without setup.
3. Change the place where a careful person would change it, and show the diff
   before writing.
4. Show the real effect of a change before it is written or applied.
5. Offer the same operations to CLI, UI, MCP and API.
6. Remain fully usable and buildable without nod.

### Non-goals and limits

- No editor, formatter or refactoring tool for arbitrary Nix code.
- nod does not write conditions, functions or new modules mechanically.
- No promise that every option has a good form. Some types are too open.
- No management of application data.
- No support for configurations without a flake in the first slices.

## Coverage of Nix

Three levels describe what a user can do without writing code:

- **Edit:** nod sets the values itself.
- **Parameters:** someone writes the logic in Nix once; nod uses and configures
  it.
- **Code:** remains handwritten; nod explains and locates it.

| Part of Nix | Example | Level |
|---|---|---|
| System options | services, networking, firewall, desktop, boot, hardware | Edit |
| Accounts and permissions | users, groups, access keys | Edit |
| User environment | dotfiles, shell, editor, themes through Home Manager | Edit |
| Structured service settings | freeform `settings`, virtual hosts, mounts | Edit |
| Packages | installed programs, selected package version for a service | Edit |
| Containers and virtual machines | declared through their options | Edit |
| Timers and simple units | run a command every night | Edit |
| Flake inputs | add a module source, pin or follow an input | Edit |
| Cache and Nix settings | trusted caches, garbage collection | Edit, with trust warning |
| Secrets | which secret a service uses | Edit the reference, never the value |
| Building blocks | "web application with domain and login" | Parameters |
| Development environments | tools and variables of a project | Edit for simple shells, otherwise Parameters |
| Images, tests and other outputs | build an ISO, run a check | Parameters |
| Disk layout | partitions and encryption | Parameters; destructive, separate confirmation |
| Package overrides and overlays | patch or rebuild a package | Parameters |
| New packages, functions, conditions | package an own application | Code |

Each row is a surface or a type within one. New surfaces are added as
descriptors with an adapter. The core knows none of these examples.

A surface qualifies if it can list its paths, describe their types, report
effective values and origins, and accept one of the supported edits or an
existing write path. A surface that lacks one of these is read-only.

## How a user interacts

### One loop everywhere

1. **Say** what you want.
2. **Resolve:** nod finds matching options and asks only if several fit.
3. **Preview:** the effect in plain language, with details on request.
4. **Confirm:** the shown diff is written.
5. **Apply:** now, later or through the team's review.
6. **Verify:** nod reports what is actually effective.

### Vocabulary

Names are proposals; collisions with existing commands must be checked.

| Command | Meaning |
|---|---|
| `nod add <thing>` | find the best way to provide something and propose it |
| `nod remove <thing>` | remove the definition, wherever it is |
| `nod set <path> <value>` | set any typed value |
| `nod unset <path>` | remove an explicit value so the default applies again |
| `nod explain <thing>` | what it is, its value, where it comes from, why it is there |
| `nod undo` | reverse the last change nod wrote, if the place is unchanged |

`add` and `set` differ in precision: `add` accepts everyday words, `set` accepts
exact paths. Both create the same intents.

### Resolution of everyday words

For `nod add <thing>`, candidates are collected in this order:

1. options defined by the user's own modules;
2. installed building blocks;
3. upstream options that enable a program or service;
4. plain packages.

The order ranks suggestions; it is not permission to guess. With one clear match
nod shows it in the preview. With several it asks and explains the difference,
for example "database server on this machine" or "only the command-line client".
Without a terminal, ambiguity is a typed error that lists the candidates.

### Example

```text
$ nod add postgresql --on hom-wrk-01

  Enable your feature "Central PostgreSQL Database" on hom-wrk-01

  Brings     PostgreSQL 18, daily dump at 02:00, monitoring, backup
  Data       /var/lib/postgresql (stays if you remove the feature)
  Affects    hom-wrk-01 only; 4 other hosts keep their value

  hosts/hom-wrk-01/configuration.nix
  +  my.features.services.postgresql.enable = true;

  [w]rite   write and [a]pply   [o]ther place   [d]etails   [c]ancel
```

This illustrates the target behaviour for a repository with its own feature
module. Without such a module, nod would propose the upstream option.

"Brings" and similar lines appear only if nod can derive them from the evaluated
configuration. Otherwise the preview says that it does not know.

### Different people, same mechanism

| Person | Typical use |
|---|---|
| Beginner | everyday words, forms, confirm |
| Experienced Nix user | `set` and `explain`, own modules as before |
| Team | the change becomes a commit or review proposal with a readable summary |
| Enterprise | own building blocks and policies about who may change which paths |
| Agent | the same typed proposal; writing and applying follow policy |

## Design

### Domain model and ports

- **`SurfaceDescriptor`**: id, supported scopes and operations, adapter.
- **`OptionDescriptor`**: path, type description, documentation, default, origin,
  visibility, read-only flag.
- **`ObservedValue`**: effective value or a typed reason why it cannot be shown,
  plus the definitions behind it.
- **`Site`**: a place in the source: file, syntactic position, edit shape,
  condition, nearby comment, reach.
- **`Intent`**: surface, scope, path, operation and value.
- **`Candidate`**: an edit at a site with the reasons for its rank.
- **`ChangeProposal`**: chosen edits, base digest, proof result and diff.
- **Ports:** query a surface, index source files, evaluate a copy, format a file.

Paths are lists of segments, because names such as `example.com` contain dots.

### Where: finding the place

**1. Collect evidence**

| Source | Tells | Weakness |
|---|---|---|
| Definition origins from evaluation | which files define a value on a system | missing for some modules, see below |
| Module graph from evaluation | which files a system imports | does not show conditions |
| Syntax index of the repository | exact position and shape | does not show whether code is active |
| Placement rules of the project | the user's decision | must be maintained |

No single source is sufficient. Origins name a file but not the exact position,
so they are combined with the syntax index.

**2. Determine reach**

For an existing definition, reach is the set of systems on which it appears as an
active definition of that value. For a new assignment, nod assumes the reach of
its closest siblings in the same block. The assumption is tested by the proof.

**3. Match with the scope**

| Situation | Proposal |
|---|---|
| Existing definition, reach equals scope | change it there |
| Existing definition reaches more systems | add a value for the requested system in its own module |
| Existing definition reaches fewer systems | show both options: widen it or add more places |
| No definition, one module with matching reach and related values | add it there |
| No definition, one system requested | that system's own module |
| Several equal places | ask, showing what else is in each file |
| No module reaches exactly this group | write to each system, or propose a shared module |

**4. Remember**

"Always here?" stores a rule: path pattern, scope and file. Rules can also
*forbid* a place and explain the alternative, for example "ports are derived from
the inventory". Rules are data in the project configuration and are listed by
`nod explain`.

### What: choosing the option

1. Search the declared options, including those of the repository.
2. For an upstream option, look for modules in the repository that define it and
   declare an own switch in the same module.
3. Test each switch in a copy: does the upstream value follow?
4. Prefer the repository's own switch and state what else it brings.

If the request matches several different things, nod asks.

### How: writing the change

| Shape found | Edit |
|---|---|
| `x = 5;` | replace the literal |
| `x = lib.mkDefault 5;` | replace the literal inside and keep the wrapper |
| `x = [ pkgs.a ];` | add `pkgs.b` |
| `x = with pkgs; [ a ];` | add `b` |
| `x = with pkgs; [ a ] ++ …;` | add to the literal part |
| `a.b = { … };` | add inside the block |
| `a.b.c = …;` as neighbours | add in the same dotted form |
| string with interpolation, function, `if` | show, do not edit |

- The element notation is derived from its neighbours. If a name inside `with`
  could mean something else there, the explicit form is used.
- A comment next to a changed value is shown in the preview, because it may
  explain why the value is what it is. Comments are never removed silently.
- The formatter declared by the project runs on the changed file only. If this
  changes unrelated lines, nod keeps the minimal edit instead.
- User input is always written as an escaped literal, never as code.

### Proof

| Level | Checks | Used |
|---|---|---|
| Syntax | the file parses and only the intended nodes changed | always |
| Value | the value is in force on every system in scope | before offering a diff |
| Isolation | the same path is unchanged on all other systems | before offering a diff |
| System | complete systems evaluate; differences are listed | before applying, or in the background |

The value check catches wrong places. The system check catches side effects such
as an additional service or failed assertion. The preview always says which
levels have completed. Systems outside the scope can still show a different
result if they embed the source tree; nod reports this separately instead of
calling it a side effect.

A value can be *effective*, *already set*, *overruled* by a stronger definition,
*conflicting* or *invalid*. Each result names the definitions involved.

### Merge traps

- An ordinary list definition replaces a list that was declared with weak
  strength, instead of joining it.
- A value defined in two places with the same strength is an error, unless the
  type can merge or both are equal.
- A forced definition elsewhere wins over any normal edit.

nod does not calculate these cases itself. It reads the evaluated result and
compares it with the request, including elements that disappeared.

### State, consistency and idempotency

- A proposal is bound to a digest of the source tree and lock file. If they
  changed meanwhile, it is located and proven again.
- Writes are atomic for the whole proposal, including changes to several
  systems.
- Repeating the same intent changes nothing.
- nod changes only the lines shown in the diff and leaves unrelated uncommitted
  work alone. If the same file has uncommitted changes, the preview says so.
  Committing is configurable and off for local use.

### Trust, security, policy, approvals and audit

- Policy can limit surfaces, paths and scopes per actor. The check runs on the
  resolved paths, not on the words the user typed.
- Path rules alone are insufficient, because some options run arbitrary commands
  as root. Policies should be allowlists.
- Secret-like values are refused as plain text, since evaluated configuration is
  readable in the Nix store. Detection is a safety net, not a guarantee.
- Adding an input, building block or cache introduces foreign code or trust and
  needs its own confirmation that shows the source.
- Documentation strings and descriptors are untrusted text for display and are
  never treated as instructions for an agent.

### CLI, catalog, MCP and schemas

Reading, proposing and writing are separate catalog operations. Applying uses the
existing deployment operations. Under ADR-006 the positional argument of host
commands is the target; here it is the subject, so targets are given with
`--on`, `--tag`, `--role` or `--all`. The ADR review must decide whether this
exception is acceptable.

Selecting several systems asks whether to write the value to each system or to a
group they share, because later members differ.

### UI

Forms are generated from option types: switch, choice, number, text, list,
nested group. Values that no form can represent, or whose place cannot be
edited, are shown with their location and marked as such. Building blocks may
supply order and labels but no separate logic.

### Observability and errors

Errors keep their stable code, name the affected path and file, suggest the next
step and give access to the unmodified Nix output. If nod cannot interpret an
error, it says so and shows the original.

## Worked cases

Expected results for the example repository, by reading its code. They become
fixtures for the spike; none has been executed yet.

| # | Request | Expected place and form | Why |
|---|---|---|---|
| 1 | Android tools off on `mob-nb-01` | change the literal in its `configuration.nix` | defined there, reach is one host |
| 2 | Gaming off on `mob-nb-01` only | new assignment in its `configuration.nix` | the role sets a default for all personal computers, so its reach is too wide |
| 3 | Gaming off on all personal computers | literal inside `mkDefault` in `roles/pc.nix` | reach equals scope |
| 4 | PostgreSQL on `hom-wrk-01` | the repository's own feature switch in the host file | upstream option would skip backup and monitoring |
| 5 | A graphical program for the user on personal computers | bare name in the list in `profiles/graphical.nix` | list uses `with pkgs`, reach is the graphical profile |
| 6 | A command-line tool for the user everywhere | question: `profiles/core.nix` or `home.nix` | both hold package lists and may reach the same machines today; which one is meant is the author's convention |
| 7 | One more group for the user on one host | warning before writing | the role defines the list with weak strength; a plain list in the host would drop the other groups |
| 8 | Different port for Mealie | literal in the feature module | defined there, active only where the feature is enabled |
| 9 | Open a firewall port on a host | explanation instead of an edit, if a rule says so | the repository derives ports from its inventory |
| 10 | A service without a feature module | upstream option in the host file, or an agent writes a feature module | nod states that the upstream option lacks the repository's usual integration |
| 11 | Allow an unfree package | location in `flake.nix` | the package set is created there, so the system option has no effect |
| 12 | Newer release of an input pinned by tag | literal in `flake.nix` plus lock update | the version is part of the address |
| 13 | PostgreSQL on `hom-srv-01` | no edit: already active | the Paperless feature enables it; found only by evaluation, since the host file does not mention it |
| 14 | PostgreSQL off on `hom-srv-01` | no edit; nod names Paperless as the reason | another feature defines the same value, so a plain opposite value would conflict |

## Edge cases

| Situation | Behaviour |
|---|---|
| Module is imported through `import file` instead of a path | evaluation may not know its file; nod falls back to the syntax index and lets the proof decide. The example repository does this for user configurations |
| Values inside nested configurations such as Home Manager | separate surface with its own origins and graph |
| Modules are found by scanning directories | works, since only the evaluated result counts; a new file must be known to Git first |
| Module is generated or inline in `flake.nix` | editable only if the value has a supported shape |
| Definition comes from an input, not from this repository | never edited; nod proposes an override in the repository |
| File is generated or marked as not to be edited | respected through rules and known markers |
| Value is computed from others | nod shows the inputs of the calculation if it can, and does not replace the calculation by a constant |
| Same file is used by several systems | the preview lists all of them |
| Value has a comment explaining it | the comment is part of the preview |
| Service removed | its data remains; the preview says so |
| Option renamed or removed after an update | reported in the update preview with affected places |
| Systems use different package sets | each is evaluated against its own |
| Package is unfree, insecure or unavailable | reason and choices; never enabled silently |
| Evaluation fails before any change | nod shows the existing problem first and does not edit |
| Repository is remote or read-only | typed refusal, or a review proposal where configured |
| Repository is deployed by pushing to a branch | applying means committing or proposing a review there; nod never switches the machine directly and never pushes without confirmation |
| Two people edit at the same time | digest check, then a normal Git conflict |
| Activation fails and the machine rolls back | the source still contains the change; nod marks it as failed and offers to reverse it before the next rollout |
| Change could cut off access to the machine | highlighted when detectable; otherwise use a trial period |
| No place passes the proof | nothing is written; nod reports what it tried |

## Delivery phases and proof strategy

### Slice 0 — Spike

Throwaway experiments against at least four real configurations: the example
repository above, a minimal one, one with Home Manager and one based on a
multi-host flake framework.

| Question | Needed result |
|---|---|
| Do the worked cases produce the expected place? | each case passes or is explained |
| How often is the first candidate right, and how often must nod ask? | measured on real past commits: compare nod's proposal with what the author did |
| Does any proven change have a wrong value or reach? | none |
| Are origins and module graph available, also for nested and scanned modules? | documented gaps with a fallback |
| How long do value, isolation and system proofs take? | measured cold and warm; value and isolation should take a few seconds |
| Do edits preserve everything else in the file? | byte comparison outside the edit |
| Do supported Nix flavours give the same results? | yes, or documented |

Replaying past commits is the most honest test, because their correct result is
already known.

### Slice 1 — Explain

Read-only: value, origin, reach and the place nod *would* edit. This is useful by
itself and tests the hardest part without risk.

### Slice 2 — Edit

`set`, `unset`, `add` and `remove` for literals and lists on systems, with
preview, proof and placement rules.

### Slice 3 — More scopes

User environments, groups of systems, inputs, verified patches from agents and
review proposals.

### Slice 4 — Interfaces

Generated forms and MCP operations over the same proposals.

### Slice 5 — Building blocks

Descriptor contract, conformance tests and a small first set of blocks.

## Risks and open product decisions

- **Speed.** One host value takes about a second in the example repository. Five
  hosts and several candidates add up. Values must be queried in one evaluation
  where possible.
- **Memory.** The example repository notes several GiB for each complete host
  evaluation. System proofs must run one after another on small machines.
- **Questions.** If nod asks too often, people will edit by hand. Replayed commits
  show how often this would happen.
- **Metadata.** Origins and the module graph are only partly documented by
  Nixpkgs and may change between releases.
- **Existing tools.** `nix-editor` already changes a named file from the command
  line. The value of nod lies in finding the place and proving the result; if
  that does not work reliably, this feature is not worth building.
- How much of the example preview, such as "brings backup", can be derived from
  evaluation without repository-specific knowledge?
- Should `nod undo` also offer to return the running system? Configuration and
  system state are different things.
- Who maintains the first building blocks, and what quality do they promise?
- Which surfaces follow after system, user and inputs? Development environments
  are a candidate, because they are useful without NixOS.
