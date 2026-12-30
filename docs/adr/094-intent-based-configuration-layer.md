# ADR-094: Intent-Based Configuration Layer for Nix

- **Status:** Proposed — not implemented; requires a live-tested spike and maintainer acceptance
- **Date:** 2026-12-30
- **Deciders:** maintainers
- **Would refine:** ADR-006 (target selection), ADR-014 (flake management), ADR-021 (scaffolding)
- **Related:** ADR-042 (configuration surface is a value), ADR-047 (machine interface), ADR-051 (governance), ADR-076 (deterministic plan), [nix-configuration-layer.spec.md](../spec/nix-configuration-layer.spec.md)

## Context

Nix is powerful, but changing a configuration requires its language, the right
option names and the ability to read its errors. nod deploys configurations but
does not help to write them.

Real configurations differ widely: custom modules, host generators, flake
frameworks, overlays, Home Manager. A tool that parses and rewrites this code
would fail on most of them. A tool that covers only packages would miss nearly
everything Nix offers.

## Decision

### 1. The unit is an intent, not a package

An intent is a typed statement about a value at a path on a *surface*, for a
*scope*:

```text
intent = (surface, scope, path, operation, value)
```

- **Surface:** an open, validated descriptor for a part of Nix with typed
  values, such as system options, user options, flake inputs or development
  environments.
- **Scope:** one system, one user, a named group, or the project.
- **Operation:** `set` a value, `include` an element in a collection, or
  `exclude` an element nod included earlier.

A package is only one kind of value. Core code names no option, package or
service.

### 2. Nix describes itself

nod builds no catalogue of its own. An adapter asks the evaluated configuration
which options exist, their type, description and default, their effective value
and which files define them. The user's own modules therefore appear exactly
like upstream ones.

### 3. nod owns one directory and never edits other files

All intents live in one directory, `nod/` by default. nod writes only there. The
user connects it once per system with one import. For a value defined elsewhere,
nod shows the location and may propose a patch; applying it is a separate,
explicit act by the user.

### 4. Intents are stored as data with a small loader

The directory contains versioned JSON documents and one static Nix loader that
turns them into ordinary module definitions. The loader is copied into the
repository and does not depend on nod, so the configuration builds with plain
Nix and keeps working if nod is removed.

JSON is the single source. nod can always show the equivalent Nix, and an eject
operation replaces the data with a normal handwritten module.

### 5. Handwritten configuration wins

Definitions from nod are stronger than defaults provided by modules and weaker
than ordinary handwritten definitions. Among nod's own scopes, the more specific
one wins: system over group over building block. Overriding a handwritten value
requires an explicit, visible marker on that intent.

### 6. Success means effective

Writing a file is not success. After every change nod evaluates the
configuration and classifies each affected intent as *effective*, *redundant*,
*shadowed*, *conflicting* or *invalid*. It also reports values that changed
although nobody asked for them. The result is based on the evaluated value, never
on the assumption that a definition took effect.

### 7. Values, not programs

The layer covers typed values. Logic such as functions, overlays, new
derivations and conditions stays in Nix code. nod can *use* such code when it is
exposed through options or outputs, and set its parameters. nod introduces no
expression language, no templating and no conditions in intent data.

### 8. Building blocks are ordinary modules

A reusable block such as "web application with domain, login and backup" is a
normal Nix module with options, plus a descriptor for presentation. Enabling it
means setting its options through the same mechanism. Anyone can publish blocks
from a flake.

### 9. One path for all users

CLI, UI, MCP and API create the same typed change proposal. Every proposal goes
through resolve, evaluate, preview, confirm and write. Writing configuration and
applying it to a machine are separate steps with separate authorization.

## Consequences

- nod works with unusual configurations because it depends on their evaluated
  result, not on their structure.
- Forms, commands and agents share one implementation and the same guarantees.
- The import line is a one-time manual step, and nod-managed values are visible
  in a separate place rather than next to related handwritten code.
- Evaluation is required for almost every operation, so speed and caching decide
  whether the feature feels good.
- Intent files are less pleasant to read than Nix. The equivalent Nix view must
  therefore be easy to reach.
- An option removed upstream makes an intent invalid. This surfaces as an error
  with a suggested replacement, never as a silent omission.

## Rejected alternatives

- **Rewrite the user's Nix files.** Not reliable for arbitrary code, and a wrong
  edit costs trust permanently.
- **Generate Nix files as the source.** Readable, but nod would need to parse
  Nix again to update them, and any hand edit could leave the supported subset.
- **Inject intents only while nod evaluates.** No import needed, but the same
  repository would produce different systems with and without nod.
- **A new, simpler language on top of Nix.** It would break at the first special
  case and has to be learned as well.
- **A curated list of supported packages and services.** Always outdated, and
  contrary to the agnostic core.
- **Force all nod values.** nod would silently override decisions the user wrote
  down.

## Proof required before acceptance

The module-system behaviour assumed here has not been live-tested. The spike in
the [specification](../spec/nix-configuration-layer.spec.md#slice-0--spike) must
confirm it, especially merge priorities, option metadata and evaluation time.
