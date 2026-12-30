# nod — Device Images and Profiles Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-30
> **Related:** [product plan](../architecture/product-plan.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-021](../adr/021-day0-provisioning-and-scaffolding.md),
> [ADR-029](../adr/029-post-activation-health-verdicts.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [day-0 provisioning](day0-provisioning-and-scaffolding.spec.md),
> [health verdicts](health-verdicts.spec.md),
> [remote enrollment](remote-enrollment.spec.md).

## Context and motivation

A user who knows containers but not Nix should be able to turn a container
image and a few settings into a managed device. In 7.1.1:

- `nod iso` builds a host's `isoImage`, but `LocalIsoBuilder` ignores
  `--format`: `raw-efi` and `qcow2` also build `isoImage`, contrary to AC2 of
  the [day-0 spec](day0-provisioning-and-scaffolding.spec.md);
- there is no generic device image that installs itself to disk;
- there is no module that maps a container image to a complete system.

The ignored format is a defect against an existing spec. It can be fixed
independently of this proposal.

## Relationship to existing capabilities and specifications

Reused, not duplicated: the image builder port (ADR-021), systemd unit health
checks and automatic rollback (ADR-029), and GitOps rollouts. A profile
produces an ordinary `nixosConfiguration`; there is no second deployment path.

## Goals and non-goals

### Goals

1. A bootable image that installs the system to disk and then enrolls.
2. A profile module with a small typed interface: image reference, environment,
   volumes, ports and restart behaviour.
3. Container images pinned by digest, so a rollout is reproducible and a
   rollback restores the previous version.
4. A failing container produces an unhealthy verdict and triggers rollback.
5. Templates (web page, signage, gateway, small server) as thin layers over
   profiles, not as special cases in the core. "Show a web page" comes first,
   because it needs only an address.

### Non-goals and limits

- No container orchestration across devices.
- No ARM or SD images in the first slice; `x86_64-linux` comes first.
- Rollback restores the system and container version, not application data.

## Design

### NixOS module and configuration

The profile is an optional module. It must evaluate without nod-specific tools
and keep generated configuration readable, so a user can take it over by hand.
Container health maps to `requiredUnits` and the existing systemd checks where
possible.

### Trust, security, policy, approvals and audit

- A distributed image contains no private key, and preferably no reusable
  token.
- The image carries the keys the device will obey, so the customer must be able
  to verify it or insert the keys locally.
- Registry credentials use the existing secret backends and never enter the Nix
  store.
- Overwriting a disk requires explicit confirmation or an explicit unattended
  setting.

### Observability and errors

Errors name the setting that caused them. Raw Nix output stays available as
detail but is not the primary message.

## Delivery phases and proof strategy

1. **Format fix:** honour `--format` or return a typed error; unit tests.
2. **Profile:** container module and health mapping; VM test with a working and
   a broken image, including automatic rollback.
3. **Self-installing image:** VM test from blank disk to enrolled node.
4. **Hardware:** the full demo on the reference device.

## Risks and open product decisions

- Podman or Docker as the runtime?
- Which device is the reference hardware?
- Offline devices: are container images part of the closure, or pulled on the
  device? The closure route reuses verified distribution but grows the store.
