# nod — Nix Configuration Layer Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed. Nix behaviour
> described here is not yet live-tested.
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
2. Work with arbitrary existing configurations after one import per system.
3. Never modify files outside the managed directory without an explicit act.
4. Show the real effect of a change before it is written or applied.
5. Offer the same operations to CLI, UI, MCP and API.
6. Remain fully usable and buildable without nod.

### Non-goals and limits

- No editor, formatter or refactoring tool for arbitrary Nix code.
- No conditions, loops or templating in intent data.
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
effective values and origins, and accept definitions as a module or through an
existing write path. A surface that lacks one of these is read-only.

## How a user interacts

### One loop everywhere

1. **Say** what you want.
2. **Resolve:** nod finds matching options and asks only if several fit.
3. **Preview:** the effect in plain language, with details on request.
4. **Confirm:** the configuration is written.
5. **Apply:** now, later or through the team's review.
6. **Verify:** nod reports what is actually effective.

### Vocabulary

Names are proposals; collisions with existing commands must be checked.

| Command | Meaning |
|---|---|
| `nod add <thing>` | find the best way to provide something and propose it |
| `nod remove <thing>` | withdraw something nod manages |
| `nod set <path> <value>` | set any typed value |
| `nod unset <path>` | withdraw a value nod manages |
| `nod explain <thing>` | what it is, its value, where it comes from, why it is there |
| `nod undo` | withdraw the last configuration change |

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
$ nod add postgresql --on server

  Enable the PostgreSQL database server on "server"

  New      service postgresql
  Data     /var/lib/postgresql (stays if you remove the service)
  Network  not reachable from other machines
  Restart  nothing else

  Set by   services.postgresql.enable = true

  [w]rite   write and [a]pply   [d]etails   [c]ancel
```

"Network" and similar lines appear only if nod can derive them from the evaluated
configuration. Otherwise the preview says that it does not know.

### Different people, same mechanism

| Person | Typical use |
|---|---|
| Beginner | everyday words, forms, confirm |
| Experienced Nix user | `set` and `explain`, handwritten modules beside it |
| Team | the change becomes a commit or review proposal with a readable summary |
| Enterprise | own building blocks and policies about who may change which paths |
| Agent | the same typed proposal; writing and applying follow policy |

## Design

### Managed directory

```text
nod/
  systems/<name>.nix     values for one system
  users/<name>.nix       values for one user environment
  groups/<name>.nix      values shared by several systems
```

- The location is configurable. nod refuses to use an existing directory that
  does not carry its marker.
- A new file has a short header that says nod manages it and that hand edits are
  allowed. New entries have a stable order and one line each where possible, so
  Git diffs and merges stay readable.
- Flake inputs live in `flake.nix`, which nod does not own. Changing them is
  always a proposed patch.
- A system file imports its groups explicitly. Selecting files by tag or role would make
  imports depend on the configuration they produce.
- Notes about why a value was set are optional. Author and time come from Git.

The user adds one import per system:

```nix
imports = [ ./nod/systems/server.nix ];
```

The managed file is ordinary Nix:

```nix
# Managed by nod. Hand edits are fine; nod keeps them.
{ pkgs, ... }:
{
  imports = [ ../groups/office.nix ];

  environment.systemPackages = [ pkgs.htop ];
  networking.firewall.allowedTCPPorts = [ 443 ];
  services.postgresql.enable = true;
  services.postgresql.package = pkgs.postgresql_17;
}
```

Setup shows this line and where it probably belongs. It verifies through
evaluation that the import works, so any host generator is supported.

### Domain model and ports

- **`SurfaceDescriptor`**: id, supported scopes, operations, adapter.
- **`OptionDescriptor`**: path, type description, documentation, default,
  declaration origin, visibility, read-only flag.
- **`ObservedValue`**: effective value or a typed reason why it is not
  representable, plus definition origins.
- **`Intent`**: the typed statement, derived from a proposal or a managed file.
- **`ManagedDocument`**: a parsed managed file, its editable entries and the parts
  nod must leave alone.
- **`ChangeProposal`**: intents to add or withdraw, base revision, evaluated
  effects, conflicts, digest.
- **Ports:** read a surface, evaluate a proposal without changing the working
  tree, and edit managed files without
  losing formatting.

Paths are lists of segments, because names such as `example.com` contain dots.
The CLI accepts Nix quoting.

### Values and references

Values are strings, numbers, booleans, null, lists and attribute sets, plus
direct references:

| Reference | Written as |
|---|---|
| package | `pkgs.<name>` |
| package or module of an input | path below an available `inputs` argument |
| file | relative path inside the repository |
| secret | the path option provided by the configured secret backend |

Whether `inputs` is available depends on the user's flake; nod checks this
instead of assuming it. Text from a user is always written as an escaped string
and never as Nix code.

### Merge rules

| Case | Rule |
|---|---|
| Single value on a system | ordinary definition; overrides module defaults |
| Same value already handwritten | detected before writing; nothing is written |
| Handwritten value added later | Nix reports a conflict with both files; nod offers to withdraw its entry |
| Element of a collection | ordinary definition; joins existing elements |
| Replacing a whole collection | only if nod is the sole source or the user explicitly forces it |
| Single value in a group | weaker than the system's own value |
| Two groups set different values | conflict; the system must decide |

An ordinary list definition can displace a default list that a module declared
with weak strength. The effect check must detect this. The strength used for
groups is an outcome of the spike.

### Effect check

| Result | Meaning | What the user sees |
|---|---|---|
| Effective | the value is in force because of nod | done |
| Redundant | it already had this value | "already set in …", nothing is written by default |
| Shadowed | another definition wins | the location and a suggested patch |
| Conflicting | evaluation cannot combine the definitions | all locations and the choices |
| Invalid | wrong type, unknown path or failed assertion | the message translated, original on request |

Additional changes that were not requested are always listed. A proposal that
does not evaluate is not written.

### State, consistency and idempotency

- A proposal is bound to a digest of the managed files, lock file and relevant
  sources. If they changed meanwhile, it is evaluated again.
- Writes are atomic for the whole proposal, including changes to several
  systems.
- Repeating the same intent changes nothing.
- nod stages only its own files and never touches unrelated work in a dirty
  repository. Committing is configurable and off for local use.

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
nested group. Values that no form can represent are shown as text with their
location. Values from handwritten code are visible and marked as not editable
here. Building blocks may supply order and labels but no separate logic.

### Observability and errors

Errors keep their stable code, name the affected path and file, suggest the next
step and give access to the unmodified Nix output. If nod cannot interpret an
error, it says so and shows the original.

## Edge cases

| Situation | Behaviour |
|---|---|
| New files are not tracked by Git | flakes do not see them; nod registers its files with Git before evaluating |
| User edits a managed file by hand | kept; parts outside the supported subset are left alone, and writing is refused if nod cannot do so safely |
| Managed file has a syntax error | location is shown; nod does not write until it is fixed |
| Import is missing or removed | detected by evaluation; nothing is reported as effective |
| Program was added by hand | `remove` shows the location and offers a patch |
| Service removed | its data remains; the preview says so |
| Same thing as system and user package | nod asks for the scope once and remembers it |
| Option renamed after an update | the update preview shows the replacement and migrates after confirmation |
| Option removed after an update | the update preview fails with affected intents before anything is applied |
| Systems use different package set versions | each system is evaluated against its own |
| Package is unfree, insecure or unavailable for the platform | reason and choices; never enabled silently |
| Package set is created outside the system options | related settings may have no effect; the effect check reports it |
| Option accepts a function or arbitrary code | read-only in nod |
| Host is renamed or deleted | orphaned file is reported, never removed silently |
| Configuration repository is remote or read-only | typed refusal, or a review proposal where configured |
| Two people change the same system | separate entries merge in Git; the same entry is a normal conflict |
| Activation fails and the machine rolls back | configuration still contains the change, so nod marks it as failed and offers to withdraw it before the next rollout |
| Change could cut off access to the machine | highlighted when detectable; otherwise use a trial period |
| Evaluation is slow | cached option catalogue, targeted value queries, visible progress |
| A module evaluates only with side effects or special arguments | uses the system's own evaluation; no reconstruction outside it |

## Delivery phases and proof strategy

### Slice 0 — Spike

Throwaway experiments against at least four real configurations: minimal, custom
module framework, Home Manager, and a multi-host flake framework.

| Question | Needed result |
|---|---|
| Which priorities behave as described, for each option type? | table backed by tests |
| Are type, description, value and definition origin available for own modules? | yes, or documented gaps |
| How long do catalogue, value query and preview take? | measured cold and warm on a large configuration |
| Can a proposal be evaluated without touching the working tree? | yes, including unregistered files |
| Do edits by nod preserve comments, order and formatting? | yes, tested by round trips on real files |
| Do managed files evaluate identically across supported Nix flavours? | yes |
| Which share of options in real use fits the value model? | measured, not estimated |

The ADR is accepted, changed or rejected on this basis.

### Slice 1 — Explain

Read-only: values, origins and reasons. Useful for every Nix user without any
change to their repository.

### Slice 2 — One system

Setup, `add`, `remove`, `set`, `unset`, previews and effect check for one
system, with fixtures for every merge rule and edge case above.

### Slice 3 — More scopes

Users, groups, several systems, references, inputs and review proposals.

### Slice 4 — Interfaces

Generated forms and MCP operations over the same proposals.

### Slice 5 — Building blocks

Descriptor contract, conformance tests and a small first set of blocks.

## Risks and open product decisions

- Is evaluation fast enough to feel interactive? If not, which parts can be
  answered from cached data without being wrong?
- Is the subset large enough for daily use and small enough to edit reliably?
- `rnix` is the parser candidate: maintained in the NixOS organisation, latest
  release 0.15.1 in October 2026. Its behaviour for this use is untested.
- How far should `add` go for words that match only a building block that is not
  installed?
- Should `nod undo` also offer to return the running system, since configuration
  and system state are different things?
- Who maintains the first building blocks, and what quality do they promise?
- Which other surfaces come after system, user and inputs? Development
  environments are a candidate, because they are useful without NixOS.
