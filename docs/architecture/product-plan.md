# nod — Product Plan

> **Status:** Proposed — planning only for the remaining product phases;
> M2.1 self-installing device image (layout v1, ADR-096) is implemented;
> DEC-3 and DEC-6 product decisions recorded 2027-01-02 (ADR-100).
> **Date:** 2026-12-30 (product decisions 2027-01-02)
> **Scope:** Product direction, first end-to-end demo, gap analysis against
> 7.1.1, and the split between this repository and the hosted service.
> **Related:** [user journeys](user-journeys.md),
> [business plan](business-plan.md),
> [roadmap](roadmap.md),
> [implementation roadmap](implementation-roadmap.md),
> [Nix augmentation planning](nix-augmentation.md),
> [ADR-021](../adr/021-day0-provisioning-and-scaffolding.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md),
> [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md).

Work described here follows
[Graduation and sequencing](nix-augmentation.md#graduation-and-sequencing):
an accepted ADR and an implementation spec come before any core change.

## Direction

nod is for everyone who is responsible for machines: a person with one PC, a
team or managed service provider, a maker of devices, and an enterprise. They
share one product with growing depth, described in
[user journeys](user-journeys.md).

The one reason to choose nod:

> **Change any machine without fear.** Know what will happen before, undo it
> when it goes wrong, and prove afterwards what was done. You stay in control,
> also when someone else operates nod for you.

| Part of the promise | Basis today | Still missing |
|---|---|---|
| Know before | plans, diffs, pinned revisions | summaries readable without Nix knowledge |
| Undo | generations, health checks, rollback | rollback on the device itself; application data |
| Prove | signed audit chain, rollout history | readable evidence report |
| Stay in control | complete self-hosted engine | customer-held keys for hosted use |

The same reason, in the words of each group:

| Audience | Message | Compared with |
|---|---|---|
| Individual | "Try anything. You can always go back." | manual changes, scripts |
| NixOS user | "Your flake, with plan, health check and rollback across all machines." | `nixos-rebuild`, deployment tools |
| Team, MSP | "Everyone sees what changes, and nobody deploys alone by accident." | runbooks, configuration management |
| Device maker | "Devices that repair themselves after a bad update, even offline." | manual updates, container device platforms |
| Enterprise | "Every change approved, traceable and under your own keys." | several separate tools |

These are target messages. Each may be used publicly only once its missing parts
are implemented; self-repair without a coordinator, for example, is not.

nod is **not** the right choice for managing Windows or macOS, for running
containers across a cluster, or for updating an application without managing the
system below it. Saying this early saves everyone time.

NixOS is the means, not a prerequisite for the user. Nix users keep full access
to the same flake, CLI and self-hosted engine.

Reaching everyone does not mean building for everyone at once. **Existing NixOS
users** come first for adoption, because the engine already serves them.
**Device makers** come first for revenue, and the demo below targets them.
Enterprise needs shape the architecture now and the feature list later.

**Website entrance (product decision 2027-01-02).** The public website leads
with **Entrance B** — device makers and teams that manage devices without Nix
knowledge — with the message "Devices that repair themselves after a bad update,
even offline" once those parts are implemented, because the first demo and
revenue target device makers. Existing NixOS users get a clearly visible
secondary entrance ("Your flake, with plan, health check and rollback across
all machines") linking to the CLI, docs and self-hosted quickstart. Public
claims remain gated by implemented features. Revisit after M3.3 conversations
if evidence contradicts the choice.

## Product ideas

| # | Idea | Outcome for the user |
|---|---|---|
| P1 | Device onboarding | Write an image to USB/SD, boot, and the device appears in the dashboard |
| P2 | Container to fleet | Provide a container image and a few settings; nod generates the complete system |
| P3 | Device templates | Kiosk, digital signage, IoT gateway, small office server |
| P4 | Forms for Nix | The UI turns typed intent data into a proven change committed to the user's own Git repository through one anchor and a vendored loader; the base repository stays the source of truth and builds without nod, so there is no lock-in |
| P4a | Nix configuration layer | Check any configuration change before it is applied, and express configuration as typed intent data with evaluation proof without writing Nix code, while hand-written Nix stays first-class |
| P5 | Assisted operations | An agent proposes a rollout, nod shows the plan, a human approves |
| P6 | Evidence report | Which device ran which version, when, and who approved it |

P2 is the leading idea because it removes the Nix requirement while keeping the
whole operating system reproducible.

### Idea details

**Container to fleet (P2).** The user enters an image reference, environment,
ports and volumes. nod resolves the image to a digest, generates a system from a
device profile and shows the plan before anything changes.

**Forms that write Nix (P4).** The user's Git repository stays the source of
truth. nod stores typed intent as schema-versioned JSON data and wires it into
the repository through one explicit anchor and a small vendored Nix loader
(read-only hand-written Nix stays untouched); generated Nix is rendered only
for preview and export/freeze. A proposal carries a preview and evaluation
proof before writing; the repository still builds with plain Nix without nod,
so there is no lock-in and no second truth.

**Nix configuration layer (P4a).** The common basis for forms, commands and
agents. First it checks changes, whoever wrote them: which systems are affected
and what differs. Then it turns typed intent data into module definitions
through the anchor/loader, prefers the repository's own options, and proves
value, isolation and complete systems by paired base/candidate evaluation
before committing or applying. Intents use `set`, `add`, explicit `override`,
`exclude-module` and `retract`; there is no fake `unset` of base values, and
conflicts or shadowed hand definitions are reported instead of silently
choosing. Ownership is derived, not stored: the evaluated Git commit is the
single truth and hand-written Nix remains a first-class input channel.
Export/freeze produces ordinary standalone Nix. In nine examined repositories
at most 40 % of past commits were simple enough for in-place editing, which is
why writing is typed intent data plus evaluation proof rather than editing
existing files. Design, evidence and edge cases:
[specification](../spec/nix-configuration-layer.spec.md),
[ADR-095](../adr/095-intent-compiled-configuration-overlays.md) (revision 2)
and, for the check/evidence direction,
[ADR-094](../adr/094-intent-based-configuration-layer.md), all proposed.

**Assisted operations (P5).** Example: "Install version 2.3 on all kiosks,
starting with five." The agent uses the existing typed operations and produces a
plan. It never approves or signs. Plans, approvals, audit and rollback make nod
suitable for this, but demand is an assumption to test.

**Evidence report (P6).** Built from the signed audit chain and rollout history.
It states facts about devices and versions and does not claim compliance with
any regulation. An SBOM can be added once
[SBOM and impact analysis](../spec/nix-sbom-and-impact-analysis.spec.md) exists.

### Further ideas, not scheduled

| Idea | Why it may matter |
|---|---|
| Connectivity guard | Return to the previous system if a release cuts the device off from its coordinator (open question in ADR-091) |
| Device replacement | Swap broken hardware and give the new device the old one's role |
| Release channels | Test, pilot and production groups with promotion between them |
| Update windows per site | Update a kiosk at night in its own time zone |
| Fleet alerts | Report devices that are silent, outdated or repeatedly failing |
| Convenience mode without customer keys | Easier start for small users; must be labelled as weaker, because the service could then deploy on its own |
| ARM and SD images | Common for signage and gateways; follows the `x86_64-linux` demo |
| Adoption of existing NixOS hosts | Lets current Nix users try the dashboard without reinstalling |

## First demo

One uninterrupted flow on one device type. `x86_64-linux` is the first platform
(product decision 2027-01-02) because the image path (including the M2.1
self-installing layout-v1 image) targets x86_64 UEFI; ARM/SD images follow
later.

**Reference hardware (product decision 2027-01-02):** one device type only — an
x86_64 UEFI fanless mini-PC, Intel N100/N305-class (or equivalent AMD), 8 GB
RAM, 128 GB SSD, dual GbE if available, standard UEFI/systemd-boot, no
vendor-specific lock-in. The exact model and purchase are recorded in M3.2;
ARM/SD are deferred. Base/runtime update proof remains QEMU only; hardware
watchdog, firmware and boot proof belongs to M3.2, which also measures install
time, update time and closure/image size over a constrained link (see
[Assumptions and risks](#assumptions-and-risks)).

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
| Image | `nod iso` builds the host's requested format (`isoImage`, `raw` or `qcow`); the 7.1.1 `--format` defect is fixed in M1.1 (unreleased). `nod.deviceImage` (M2.1, ADR-096) builds a self-installing layout-v1 image for `x86_64-linux` UEFI (raw/qcow2) and installs offline to disk; private keys/tokens stay out of the image | No ARM/SD, Disko, ISO or reproducibility claim |
| Enrollment | Signed one-time tokens, local token-file enrollment in the daemon, enrollment wire messages | No operator command to issue tokens, and no runtime handler for the enrollment messages: a device cannot yet register itself with a coordinator |
| Connectivity | Outbound Iroh with relays and TLS fallback | Operated relay; soak tests behind real NAT/CGNAT |
| Container | `nod.deviceProfile` (M2.3, ADR-097) maps a digest-pinned container image plus env/ports/volumes/restart settings to a Podman-backed NixOS system; opt-in in-store archive mode; runtime credential files only; any NixOS configuration can be deployed | UI/config generation and profile resolution for accepted devices (CFG-3/M3.1); container health mapping and automatic rollback (M2.4); no rootless/Docker/compose in M2.3 |
| Rollout | GitOps plans, canaries, pull permits, late catch-up for intermittent hosts | A service that turns UI input into commits and plans |
| Health and rollback | systemd unit checks and automatic rollback, triggered by the coordinator | Container-level health mapped to those checks; rollback on the device when the coordinator is unreachable; messages readable without Nix knowledge |
| Overview | TUI dashboard, status, events, metrics, signed audit | Web UI and an API behind it |

## Direction specifications (document index)

Status is tracked per item (2026-12-31); acceptance of an ADR/spec does not
claim implementation:

1. [Remote enrollment](../spec/remote-enrollment.spec.md) — a device registers
   itself with its coordinator. **ADR-092 Accepted 2026-12-31, normative spec
   complete (M1.3); implementation not started.**
2. [Customer-held deployment authority](../spec/customer-held-deployment-authority.spec.md)
   — a hosted service cannot deploy what the customer has not signed. This does
   not hold in 7.1.1 and is a precondition for hosting customer fleets.
   **ADR-091 Accepted 2026-12-31, normative spec complete (M1.2); core
   implementation landed unreleased on `develop` 2027-01-01 with `vm-authority`
   proof; DEC-3 build location and trusted-builder operation resolved 2027-01-02
   by [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)
   (customer-owned builder/CI default; dedicated single-customer builder per
   pilot when none; no shared build farm; contract unchanged); signing GUI and
   hosted UI remain open.**
3. [Device images and profiles](../spec/device-images-and-profiles.spec.md) —
   self-installing images, container-based device systems and the base/runtime
   update path. **Phase 2a device-profile module (M2.3) implemented per
   [ADR-097](../adr/097-device-profile-module.md); phase 3a self-installing
   image (M2.1, layout v1) implemented per
   [ADR-096](../adr/096-self-installing-device-image.md); phase 3b enrollment
   is M2.2; phase 2b health/rollback (M2.4) implemented per
   [ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md);
   Phase 4 base/runtime updates and compatibility promise (DEC-4) implemented
   per [ADR-099](../adr/099-device-base-and-runtime-update-path.md).**
4. [Nix configuration layer](../spec/nix-configuration-layer.spec.md) — change
   any typed part of a Nix configuration without writing code. **ADR-095
   revision 2 Accepted with CFG-1 conditions; CFG-1 spike complete; CFG-2
   read-only `config_check`/`config_explain` and CFG-3 greenfield intent
   compiler (`device-container` template, loader v1, `config_propose`,
   `config_check --full`), CFG-4a existing-repository intent compiler
   (init/verify, coverage, propose evidence/undo, local commit/undo,
   freeze/export) and CFG-4b schema/loader v2 (exclude-module, snapshot
   remove/freeze, selectors/refresh, package kind, `init --upgrade`)
   implemented off by default; CFG-4c and CFG-4d implemented off by default;
   CFG-5+ pending.**

Design decisions for the first two are accepted in
[ADR-091](../adr/091-customer-held-deployment-authorization.md) and
[ADR-092](../adr/092-remote-device-enrollment.md). ADR-091 implies that
customers sign releases with software they run themselves, so the hosted
product cannot be browser-only.

The web UI and other hosted parts are specified in the service repository.

## Repository split

| This repository (open source) | Separate service repository |
|---|---|
| Image building, enrollment, device-profile module | Web UI and API |
| Delivery/authorization separation in the protocol | Accounts, tenants, SSO, roles |
| Container health mapping, readable errors | Operated coordinator, relay and cache (no shared build farm; dedicated single-customer builder per engagement per [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)) |
| Generic ports, events and audit export | Billing, alerting, retention, reports |

The boundary of ADR-069 stays unchanged: self-hosted nod remains complete, with
no license gate, phone-home or tenant logic in the core. The service sells
operation and convenience, not withheld core features.

## Hosted service, first version

Four functions are enough for the first version:

1. add a device with a token;
2. see whether it is online, which version it runs and whether it deviates;
3. roll out a customer-signed release, with rollback;
4. see who changed what and when.

The approval step works as described in
[Signing experience](../spec/customer-held-deployment-authority.spec.md#signing-experience).

Pilots run on one isolated instance each. This avoids building tenancy before
it is needed and limits the damage of a mistake.

Builds are not a hosted service function in the first version
([ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)): there
is no shared build farm. Every release is built by a customer-appointed trusted
builder; a customer-owned builder/CI is the default and preferred route, and a
customer without one uses one dedicated, single-customer builder per pilot
operated by the maintainer or a consultancy as part of a setup/support
engagement. An operated binary cache may serve public/store closures by digest
in pilots, but it does not replace builder trust and does not make the service a
builder. A shared multi-tenant operated builder is deferred with an explicit
trigger and requirements.

There is no lock-in: moving from hosted to self-hosted must keep signed
audit-chain entries and rollout history with valid signatures, exportable and
importable in a documented, versioned, self-verifying format (product
commitment 2027-01-02; not yet specified or implemented, and required before
any self-hosted/exit claim, M4.3).

## Assumptions and risks

| Assumption or risk | How it is tested or reduced |
|---|---|
| Teams with devices want this without knowing Nix | Product decision 2027-01-02: hypothesis to validate; M3.3 structured conversations (≥5 recorded conversations with device makers/Nix consultancies using the business-plan questions); checkpoint one paying pilot by 2027-06-30 (business plan); if missed, reconsider target group before adding features. No feature investments based on assumed demand beyond the demo path |
| Container users value control of the whole system | Compare with the update process they use today in the M3.3 conversations |
| A local signing step is acceptable | Product decision 2027-01-02: local signing stays mandatory/default for customer-held mode; no service-side signing of release authorizations and no weakening to hosted keys. CLI + small local desktop signer first; validate usability with a non-Nix person in the M3.2 demo and pilots M4.1; if friction blocks people, improve the local signer UX/key options (additive, e.g. future phone wallet/HSM), not the trust model. Managed mode stays explicit opt-in future |
| Nix errors can be made understandable | Product decision 2027-01-02: approach proven on real captured assertions (M2.4); continue collecting real failures in M3.2/M4.3 and give each new failure class a typed/readable finding with raw detail fallback; no claim of full translation; public "readable errors" claims only for shown real failure classes |
| Closure size is acceptable on slow links | Product decision 2027-01-02 measurement gate in M3.2 on the reference hardware over a constrained link (10 Mbit/s down, 2 Mbit/s up, 50 ms RTT; plus a slower ~5 Mbit/s check): record install time (offline image install is unaffected), initial enrollment/update download, typical incremental update and closure/image size. Acceptance for public slow-link claims: a typical device-profile release reaches a device within 15 minutes initial download and a typical incremental update within 5 minutes at 10 Mbit/s; if exceeded, prioritize closure slimming/cache/delta work before making the claim. Publish measured numbers, not guarantees |
| Fast development outpaces review | Product decision 2027-01-02: external security review is a mandatory gate in M4.2 before any customer production use; scope includes ADR-091 authority/closed remote paths/rollback, ADR-092 enrollment attacks, ADR-099 update/boot fallback, Policy v2/approvals/agent ban (ADR-051/095), ADR-100 builder/trust boundary and hosted-service boundary; findings fixed and re-reviewed. Pilots before completion run isolated with explicit customer consent; use grant/setup revenue for the review |
| Frequent breaking releases deter users | Compatibility promise and upgrade path stated and implemented before pilots (DEC-4, ADR-099): one customer-signed NixOS closure update unit, boot-level fallback via systemd-boot boot counting/`nod.bootAssessment`, N and N-1 skew with rollback-safe state enforced by 7.2.1 state fixtures, additive protocol/status changes, layout v1 updateable in place with early refusal of layout changes, option renames via `mkRenamedOptionModule`, pinned/bootCounting-capable nixpkgs assertion, image as day-0 installer with reflash recovery |
| Alternatives already serve part of the need | Product decision 2027-01-02 positioning baseline: NixFleet (signed GitOps for NixOS fleets), Thymis (web dashboard/device provisioning), balena and Mender (container device update platforms). Differentiators: whole-system NixOS reproducibility, local/offline health rollback, customer-held keys/local signing, complete self-hosted core/no lock-in. Do not publish a feature/price comparison table before a dated, verified M3.3 evaluation; revisit quarterly |
| Moving hosted → self-hosted could lose history | Product commitment 2027-01-02 (DEC-6): signed audit-chain entries and rollout history must be exportable in a documented, versioned, self-verifying format and importable into self-hosted nod; customer-held signatures stay valid (no service re-signing); core owns the format and verifier; specify implementation-ready and implement before any self-hosted/exit claim (M4.3). Not implemented today |
| Customers without their own builder block pilots | Decided by [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md): customer-owned builder/CI is the default; one dedicated single-customer builder per pilot when none; no shared build farm; operated cache allowed without replacing builder trust |

## Sequence

1. **M1 — Foundations:** `nod iso --format` fixed (M1.1, unreleased); review
   ADR-091 and ADR-092; complete their specs.
2. **M2 — Device path:** self-installing image (M2.1 done, ADR-096),
   enrollment end to end (M2.2), device-profile module (M2.3 done, ADR-097),
   container health and rollback in a VM test (M2.4).
3. **M3 — Demo:** minimal web UI in the service repository (configuration
   generated/validated through core typed operations), physical hardware on the
   reference x86_64 UEFI mini-PC, one-page guide, slow-link measurement gate.
4. **M4 — Pilots:** one isolated instance per pilot, customer-owned builder or
   one dedicated single-customer builder per pilot when needed (ADR-100),
   long-running devices with a published reliability record, host-to-self-hosted
   history export/import before exit/self-hosted claims, external security
   review (M4.2).
5. **M5 — Self-service platform:** tenancy, SSO, billing and further templates,
   ordered by what pilots actually needed.

User conversations and public presentation run alongside M1–M3 rather than
after M5. Trust, field reliability and feedback take calendar time that faster
implementation does not shorten.

The [Nix configuration layer](../spec/nix-configuration-layer.spec.md) is a
separate track. Its CFG-1 spike, CFG-2 read-only *explain* slice and CFG-3
greenfield intent compiler need nothing from M1–M3. Its later slices replace
demo-specific forms where they are ready in time.

A feature outside this sequence starts only if the maintainers need it in their
own operations, two prospective users raise the problem independently, or a
pilot cannot start without it.

Ordered open work, dependencies, acceptance and decision blockers are tracked
in the living [implementation roadmap](implementation-roadmap.md).

## Product decisions (2027-01-02)

Recorded as decisions taken under the maintainer's delegation of product
decisions to the lead session on 2027-01-02 ("Da kannst du doch entscheiden, du
weißt doch was für Nod wichtig ist und in welche Richtung es sich noch
entwickeln wird.."), not as verified market or pilot needs. Validation evidence
is tracked as explicit milestone gates in the
[implementation roadmap](implementation-roadmap.md)
(`M3.2`/`M3.3`/`M4.1`/`M4.2`/`M4.3`); the `DEC-6` row is `Done/recent` there.
Build location and trusted-builder operation (DEC-3) are decided in
[ADR-100](../adr/100-trusted-builder-operation-and-build-location.md).

1. **Local signing.** Local signing stays mandatory/default for customer-held
   mode; no service-side signing of release authorizations and no weakening to
   hosted keys. CLI + small local desktop signer first; validate usability with
   a non-Nix person in the M3.2 demo and pilots M4.1; if friction blocks
   people, improve the local signer UX/key options (additive, e.g. future phone
   wallet/HSM), not the trust model. Managed mode stays explicit opt-in future.
2. **Website entrance.** The public website leads with **Entrance B** — device
   makers and teams that manage devices without Nix knowledge — with "Devices
   that repair themselves after a bad update, even offline" once those parts are
   implemented, because the first demo and revenue target device makers.
   Existing NixOS users get a clearly visible secondary entrance ("Your flake,
   with plan, health check and rollback across all machines") linking to the
   CLI, docs and self-hosted quickstart. Public claims remain gated by
   implemented features. Revisit after M3.3 conversations if evidence
   contradicts.
3. **History moves hosted → self-hosted in full, including signatures.** Yes —
   no lock-in includes history. Signed audit-chain entries and rollout history
   must be exportable in a documented, versioned, self-verifying format and
   importable into self-hosted nod; customer-held signatures stay valid (no
   service re-signing); the service may store/serve but must not be the sole
   holder. Core owns the format and verifier; it must be specified
   implementation-ready (new spec/ADR amendment if data formats change) and
   implemented before any self-hosted/exit claim (M4.3). A product commitment,
   not implemented today.
4. **Readable Nix errors.** The approach is proven on real captured assertions
   (M2.4); continue collecting real failures in M3.2/M4.3 and give each new
   failure class a typed/readable finding with raw detail fallback. No claim of
   full translation; public "readable errors" claims only for shown real
   failure classes.
5. **Closure size and install time on slow links.** Measurement gate in M3.2 on
   the reference hardware over a constrained link (10 Mbit/s down, 2 Mbit/s up,
   50 ms RTT; plus a slower ~5 Mbit/s check): record install time (offline
   image install is unaffected), initial enrollment/update download, typical
   incremental update and closure/image size. Acceptance for public slow-link
   claims: a typical device-profile release reaches a device within 15 minutes
   initial download and a typical incremental update within 5 minutes at
   10 Mbit/s; if exceeded, prioritize closure slimming/cache/delta work before
   making the claim. Publish measured numbers, not guarantees.
6. **Pilot demand.** A hypothesis to validate: M3.3 structured conversations
   (≥5 recorded conversations with device makers/Nix consultancies using the
   business-plan questions); checkpoint one paying pilot by 2027-06-30
   (business plan); if missed, reconsider the target group before adding
   features. No feature investments based on assumed demand beyond the demo
   path.
7. **Alternatives comparison.** Positioning baseline: NixFleet (signed GitOps
   for NixOS fleets), Thymis (web dashboard/device provisioning), balena and
   Mender (container device update platforms). Differentiators: whole-system
   NixOS reproducibility, local/offline health rollback, customer-held
   keys/local signing, complete self-hosted core/no lock-in. Do not publish a
   feature/price comparison table before a dated, verified M3.3 evaluation;
   revisit quarterly.
8. **External security review.** Mandatory gate in M4.2 before any customer
   production use; scope includes ADR-091 authority/closed remote
   paths/rollback, ADR-092 enrollment attacks, ADR-099 update/boot fallback,
   Policy v2/approvals/agent ban (ADR-051/095), ADR-100 builder/trust boundary
   and hosted-service boundary; findings fixed and re-reviewed. Pilots before
   completion run isolated with explicit customer consent; use grant/setup
   revenue for the review.
9. **Reference hardware for the physical demo (M3.2).** One device type only —
   an x86_64 UEFI fanless mini-PC, Intel N100/N305-class (or equivalent AMD),
   8 GB RAM, 128 GB SSD, dual GbE if available, standard UEFI/systemd-boot, no
   vendor-specific lock-in; exact model/purchase recorded in M3.2; ARM/SD
   deferred. Base/runtime update proof remains QEMU only; hardware
   watchdog/firmware/boot proof belongs to M3.2.
10. **NixOS configuration for an accepted device.** nod core owns configuration
    generation/validation via `nod.deviceProfile`, the canonical
    `device-container` template and the typed intent/config compiler; the
    service never generates or keeps a competing Nix configuration or second
    truth. For the first M3.1 demo the service UI collects image
    reference/env/ports/volumes and commits/renders configuration through core
    typed operations (template/deviceProfile/intent/config); manual operator
    assignment of an existing config/profile at enrollment (M2.2) remains
    valid; hand-written Nix stays first-class.

Already resolved and reaffirmed: screenless device recognition (M2.2),
Podman runtime and digest-pulled images/credential paths (M2.3), and the
compatibility promise/upgrade path (DEC-4, ADR-099).

## Open questions

Direction-specific questions live in the specs above. Where builds run is
resolved by ADR-100; the remaining product questions are resolved or gated in
[Product decisions (2027-01-02)](#product-decisions-2027-01-02).

1. ~~Where are builds performed for customers without their own builder?~~
   **Resolved 2027-01-02 (DEC-3,
   [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)):**
   every release is built by a customer-appointed trusted builder;
   customer-owned builder/CI is the default and preferred route; a customer
   without one uses one dedicated single-customer builder per pilot operated by
   the maintainer or a consultancy as part of a setup/support engagement; no
   shared multi-tenant build farm is offered now (trigger and requirements
   recorded in ADR-100); an operated binary cache may serve public/store
   closures by digest without replacing builder trust; the trusted-builder
   statement contract, wire formats and schemas are unchanged.
2. ~~How are the nod runtime and the base system themselves kept up to date?~~
   **Resolved 2027-01-01 (DEC-4, ADR-099):** one customer-signed NixOS system
   closure is the only update unit (nod package, nixpkgs, kernel, initrd,
   systemd-boot); existing GitOps pull + ADR-098 health/rollback apply; boot
   counting and `nod.bootAssessment` add automatic boot fallback; no separate
   self-updater/A-B partitions/reflash-only path; compatibility promise and
   layout-v1 in-place updates are binding before pilots; image is a day-0
   installer only with reflash as last-resort recovery.
