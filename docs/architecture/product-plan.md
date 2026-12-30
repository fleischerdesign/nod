# nod — Product Plan: Device Fleets Without Nix Knowledge

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-30
> **Scope:** Product direction, first end-to-end demo, gap analysis against
> 7.1.1, and the split between this repository and the hosted service.
> **Related:** [roadmap](roadmap.md),
> [Nix augmentation planning](nix-augmentation.md),
> [ADR-021](../adr/021-day0-provisioning-and-scaffolding.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md).

Work described here follows
[Graduation and sequencing](nix-augmentation.md#graduation-and-sequencing):
an accepted ADR and an implementation spec come before any core change.

## Direction

The first target user is a small team that ships Linux devices to customer
sites (kiosks, signage, gateways, edge boxes). The devices sit behind networks
the team does not control and are often offline. The team knows containers, not
necessarily Nix.

The promise:

> nod keeps your devices up to date, even behind someone else's firewall and
> with long offline periods. A failed update rolls back, and every change is
> traceable.

NixOS is the means, not a prerequisite for the user. Nix users keep full access
to the same flake, CLI and self-hosted engine.

## Product ideas

| # | Idea | Outcome for the user |
|---|---|---|
| P1 | Device onboarding | Write an image to USB/SD, boot, and the device appears in the dashboard |
| P2 | Container to fleet | Provide a container image and a few settings; nod generates the complete system |
| P3 | Device templates | Kiosk, digital signage, IoT gateway, small office server |
| P4 | Forms that write Nix | The UI commits readable Nix to the user's own Git repository, so there is no lock-in |
| P5 | Assisted operations | An agent proposes a rollout, nod shows the plan, a human approves |
| P6 | Evidence report | Which device ran which version, when, and who approved it |

P2 is the leading idea because it removes the Nix requirement while keeping the
whole operating system reproducible.

## First demo

One uninterrupted flow on one device type. `x86_64-linux` is the proposed first
platform because the current image path already targets ISO output; ARM/SD
images follow later.

1. Boot a prepared image on a real device.
2. The device enrolls and appears in a minimal web dashboard.
3. Deploy a container by entering its image reference and settings.
4. Deploy a deliberately broken version.
5. Health checks fail, the device rolls back, and the dashboard shows why.

**Done when**

- a person without Nix knowledge completes steps 1–4 using only the UI and a
  one-page guide;
- the device needs no inbound port;
- rollback in step 5 happens without operator action;
- a device that was offline during a rollout catches up after reconnecting;
- the flow is covered by a NixOS VM test and has run on physical hardware.

**Not in the demo:** multi-tenancy, SSO, billing, ARM images, and any
augmentation direction the flow does not need.

## Gap analysis (7.1.1)

| Step | Available today | Missing |
|---|---|---|
| Image | `nod iso` builds a host's `isoImage` | `LocalIsoBuilder` ignores `--format`: `raw-efi` and `qcow2` also build `isoImage`. No generic device image that installs itself to disk |
| Enrollment | Signed one-time tokens, local token-file enrollment in the daemon, enrollment wire messages | No operator command to issue tokens, and no runtime handler for the enrollment messages: a device cannot yet register itself with a coordinator |
| Connectivity | Outbound Iroh with relays and TLS fallback | Operated relay; soak tests behind real NAT/CGNAT |
| Container | Any NixOS configuration can be deployed | Device-profile module mapping an image reference and settings to a system; image digest pinning |
| Rollout | GitOps plans, canaries, pull permits, late catch-up for intermittent hosts | A service that turns UI input into commits and plans |
| Health and rollback | systemd unit checks and automatic rollback | Container-level health mapped to those checks; messages readable without Nix knowledge |
| Overview | TUI dashboard, status, events, metrics, signed audit | Web UI and an API behind it |

## Security requirement: customer-held signing keys

Whoever can authorize a deployment effectively has root on the device. The
hosted service must therefore be unable to deploy anything the customer has not
signed, even if the service is fully compromised.

**This does not hold today for a hosted coordinator.** Under ADR-079 a target
requires the authenticated peer to be the permit signer, and the configured
coordinator is that signer. A coordinator operated by the service would hold
deployment authority.

An ADR has to decide how to separate *delivery* from *authorization*. The
candidate direction is that the hosted service relays permits as opaque signed
documents, while the target verifies a customer-held key over the closure
digest, target, action, epoch and expiry. The ADR must also cover:

- `exec.*` requests, desired state, policy updates and delegation grants, which
  must not offer a path around the customer signature;
- who builds, since signing a digest is only meaningful if the customer trusts
  the build;
- automatic rollback, which must work without a new customer signature;
- key loss, rotation and recovery.

## Repository split

| This repository (open source) | Separate service repository |
|---|---|
| Image building, enrollment, device-profile module | Web UI and API |
| Delivery/authorization separation in the protocol | Accounts, tenants, SSO, roles |
| Container health mapping, readable errors | Operated coordinator, relay and cache |
| Generic ports, events and audit export | Billing, alerting, retention, reports |

The boundary of ADR-069 stays unchanged: self-hosted nod remains complete, with
no license gate, phone-home or tenant logic in the core. The service sells
operation and convenience, not withheld core features.

## Sequence

1. **M1 — Foundations:** fix `nod iso --format`; ADR and spec for remote
   enrollment; ADR for customer-held signing keys.
2. **M2 — Device path:** self-installing image, enrollment end to end,
   device-profile module, container health and rollback in a VM test.
3. **M3 — Demo:** minimal web UI in the service repository, physical hardware,
   one-page guide.
4. **M4 — Pilots:** one isolated instance per pilot, long-running devices with a
   published reliability record, external security review.
5. **M5 — Self-service platform:** tenancy, SSO, billing and further templates,
   ordered by what pilots actually needed.

User conversations and public presentation run alongside M1–M3 rather than
after M5. Trust, field reliability and feedback take calendar time that faster
implementation does not shorten.

A feature outside this sequence starts only if the maintainers need it in their
own operations, two prospective users raise the problem independently, or a
pilot cannot start without it.

## Open questions

1. Which physical device is the reference hardware for the demo?
2. Podman or Docker as the container runtime of the device profile?
3. Where are builds performed for customers without their own builder?
4. Where does the customer signing key live for users without a CLI: browser,
   hardware token or a small local agent?
5. How are the nod runtime and the base system themselves kept up to date?
