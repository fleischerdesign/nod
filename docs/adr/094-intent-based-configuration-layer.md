# ADR-094: Verified In-Place Editing of Nix Configurations

- **Status:** Proposed — not implemented; writing model superseded by ADR-095; requires a live-tested spike and maintainer acceptance
- **Date:** 2026-12-30 (third draft)
- **Deciders:** maintainers
- **Would refine:** ADR-006 (target selection), ADR-014 (flake management), ADR-021 (scaffolding)
- **Related:** ADR-047 (machine interface), ADR-051 (governance), ADR-076 (deterministic plan), [ADR-095](095-intent-compiled-configuration-overlays.md) (supersedes the writing model), [nix-configuration-layer.spec.md](../spec/nix-configuration-layer.spec.md)

> **Writing model superseded (2026-12-30; revised 2026-12-31):**
> [ADR-095](095-intent-compiled-configuration-overlays.md) revision 2 replaces
> in-place editing of existing files with typed intent data, a vendored Nix
> loader and one explicit anchor (or overlay repository) plus paired
> base/candidate evaluation proof. This ADR's check-first direction, evaluation
> proof, repository measurements and edge cases remain input to ADR-095 and the
> [specification](../spec/nix-configuration-layer.spec.md).

## Context

nod should let people change a Nix configuration without writing Nix. Two
questions decide whether that works: *where* does a change belong, and *how* is
it written there? Earlier drafts avoided both by keeping nod's values in a
separate directory, first as JSON, then as Nix.

Checking that idea against a real five-host configuration
([nixfiles](https://github.com/fleischerdesign/nixfiles)) showed that it is
wrong:

- The configuration already has an obvious place for host decisions,
  `hosts/<name>/configuration.nix`. A second place would split them.
- Enabling PostgreSQL there means `my.features.services.postgresql.enable`. That
  option also sets up backup, monitoring and storage. Writing the upstream
  option elsewhere would bypass all of it.
- Packages of a user belong in one of several profile files, depending on which
  machines should get them.

The same check produced encouraging measurements, taken with the `rnix` 0.15.1
parser outside this repository:

| Observation | Result |
|---|---|
| Files parsed and printed back identically | 194 of 194 |
| Values in host files that are plain literals | 262 of 299 (88 %) |
| Values in inventory files that are plain literals | 175 of 183 (96 %) |
| Values in the user's files that are plain literals | 115 of 138 (83 %) |
| Values in feature modules under a condition | 2,032 of 2,498 (81 %) |

The classification is approximate and covers one configuration. It suggests that
the files in which people make *decisions* are simple, while complexity sits in
modules that implement them.

That repository also documents evaluation times on one of its hosts: about 1
second for a single value and about 50 seconds for a complete system.

A second check compared nine public configurations with very different
structures and 1,644 of their commits. At most 40 % of these commits could be
written mechanically with the shapes proposed here (28 % to 58 % per repository).
Several structures break simple assumptions: features activated by imports,
host files in a custom format, files that contribute to named groups, and a
repository whose NixOS systems do not appear in its flake. Details are in the
[specification](../spec/nix-configuration-layer.spec.md#evidence-from-nine-repositories).

## Decision

nod separates two abilities. **Checking** a change works on evaluated systems and
is independent of how a repository is organised. **Writing** a change is a
convenience for simple cases. Checking is the foundation and is built first.

### 1. Edit in place

nod changes the user's own files, at the place where a careful person would
change them. There is no managed directory, no second format and no ownership
marker. The result is ordinary Nix that needs no nod.

### 2. Heuristics suggest, evaluation decides

nod never relies on having understood the code. It works in four steps:

1. **Locate** candidate places.
2. **Edit** a temporary copy.
3. **Prove** by evaluation that the requested value is in force on exactly the
   requested systems and unchanged on all others.
4. **Offer** the proven change as a diff.

A candidate that fails the proof is discarded and the next one is tried. If none
remains, nod says so and changes nothing. A wrong guess therefore costs time, not
correctness.

### 3. Where: match reach to scope

Every place in a configuration has a *reach*: the systems on which a definition
there takes effect. Every request has a *scope*: the systems it is meant for. The
right place is one whose reach equals the scope.

Reach comes from evaluation, not from file names: on which systems does an
existing definition from this place appear, and which systems import the module?
Conditions matter, because a module may be imported everywhere but active on one
machine.

Order of preference:

1. the place that already defines this value, if reach equals scope;
2. a place that defines closely related values, with matching reach;
3. the module that only this system uses;
4. otherwise a question to the user.

Answers can be saved as placement rules in the project configuration, so the same
question is not asked twice.

### 4. What: prefer the user's own abstraction

If the repository contains its own option that leads to the requested effect, nod
proposes that option before the upstream one. It recognises candidates because
the module declares an option and defines the upstream value depending on it, and
confirms them by evaluation.

### 5. How: a small set of proven edit shapes

nod performs only edits it can do without loss:

- replace a literal value;
- add or remove an element of a literal list, in the notation used there;
- add or remove the import of an existing module file;
- add or remove an assignment next to its siblings, in the nesting used there;
- change a literal in a flake input and update the lock file.

Comments and order are preserved. Afterwards the project's own formatter runs on
the changed file. Anything else, such as values computed by functions, is shown
with its location but not edited mechanically.

### 6. The same proof for changes from elsewhere

Most changes in the examined repositories are beyond these shapes. A person or an
agent writes them, and nod accepts the patch as input and runs the same proof. Writing new modules is thus
possible with an agent, while nod judges the result by evaluation.

The core is deterministic and needs no language model. The same repository state,
request and placement rules lead to the same proposal. Language models stay
outside and use the same operations as every other client.

### 7. Nix describes itself

Options, types, descriptions, effective values and origins come from the
evaluated configuration. Where an origin is missing, nod finds the place by
changing a copy and observing the result. Core code names no option, package, service or
repository layout. Packages are one kind of value among many.

### 8. One path for all interfaces

CLI, UI, MCP and API create the same typed proposal. Writing files and applying
a configuration to machines remain separate steps with separate authorization.

## Consequences

- nod does not support every structure equally. It must recognise when it cannot
  edit and still be able to check.
- nod fits into existing repositories and respects their abstractions.
- Common repositories need no setup; unusual ones name how to obtain their
  systems. There is no nod-specific state to migrate or remove.
- Users see a normal diff and can learn from it.
- nod must run several evaluations for one change. Single-value checks can feel
  interactive; complete system comparisons cannot and must run in the background
  or before applying.
- Some requests end in a question or in "this needs code". This is preferable to
  a plausible but wrong edit.
- nod depends on a Nix parser and on module-system metadata that is only partly
  documented.
- New users receive a simple, conventional layout from `nod init`, which nod
  edits like any other.

## Rejected alternatives

- **A directory only nod writes to** (second draft). Technically simple, but it
  splits decisions over two places, competes with handwritten values and
  bypasses the user's own modules.
- **JSON with a loader** (first draft). Adds an unfamiliar format on top.
- **Edit by file-name conventions.** Every repository differs.
- **Let an agent edit without proof.** Fast and flexible, but errors would be
  noticed only on the machine.
- **Require a specific repository layout.** Would exclude exactly the users who
  already have a configuration.

## Proof required before acceptance

The parser and commit results above are measured. Everything that depends on Nix evaluation
is **not yet tested**: reach calculation, origins, own-option detection and the
time for a complete proof. The spike in the
[specification](../spec/nix-configuration-layer.spec.md#slice-0--spike) decides
whether this ADR is accepted, changed or rejected.
