# nod — User Journeys: From One Machine to an Enterprise Fleet

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-30
> **Related:** [product plan](product-plan.md),
> [business plan](business-plan.md),
> [Nix augmentation planning](nix-augmentation.md),
> [customer-held deployment authority](../spec/customer-held-deployment-authority.spec.md),
> [remote enrollment](../spec/remote-enrollment.spec.md),
> [device images and profiles](../spec/device-images-and-profiles.spec.md).

## One product, growing depth

nod serves a person with one machine and an organisation with thousands. There
is one engine and one set of concepts: *system*, *release*, *plan*, *approval*,
*rollout*, *history*. Larger users turn on more controls; they do not switch to
a different product.

Rules that keep this true:

1. **Growth never requires a rebuild.** Repository, device identities, history
   and keys stay when a person becomes a team or an enterprise.
2. **Each stage adds at most one new concept.** Nobody meets tenants, policies
   or key ceremonies before needing them.
3. **Safe behaviour is the default everywhere.** Plan before change, health
   check after it and rollback on failure are not enterprise features.
4. **The exit is always open.** The Nix configuration belongs to the user.
   Moving from hosted to self-hosted is a release that points devices to another
   coordinator.
5. **Simple views hide detail, they do not remove it.** Every form and message
   leads to the underlying Nix, plan and logs.

## Who arrives, and what they need first

| | Individual | Team or MSP | Device maker | Enterprise |
|---|---|---|---|---|
| Typical start | own PC, home server | shared servers, several customers | kiosks, gateways at customer sites | existing estate, strict rules |
| Nix knowledge | none to expert | mixed | often none | a few experts |
| First value | undo a bad change | see and coordinate all changes | reach offline devices safely | prove who changed what |
| Operation | self-hosted, or hosted for free | either | mostly hosted | self-hosted or dedicated |
| Release approval | the person | one colleague | release manager | separate roles, own keys |
| Price | free | plan with base price | plan with base price | contract with support |

Individuals matter although they rarely pay: they test, recommend and bring nod
to work. The self-hosted path must therefore stay excellent by itself.

## The first ten minutes

Two entrances lead to the same product.

### Entrance A: "I already have NixOS"

1. Run nod against the existing flake without installing anything.
2. See the machines it finds and what a deployment would change. Nothing is
   modified.
3. Apply one change and undo it.
4. Optional: enable the node runtime to manage further machines.

Value comes before any account, daemon or migration.

### Entrance B: "I have a device and something to run on it"

1. **Choose.** Pick a template: show a web page, run a container, or small
   server. Enter the address or the image.
2. **Write.** Download the image, write it to a USB stick, boot the device.
3. **Recognise.** The device shows a short code. The same code appears in the
   dashboard; the user confirms "this is mine".
4. **Change.** Edit one setting, read a plain-language summary and confirm.
5. **Break it on purpose.** "Test a failing update" deploys a prepared faulty
   release. The device fails, recovers and explains what happened.

Step 5 is the central moment: rollback is seen, not promised.

The same update unit also carries the base system: a release can change the
kernel, initrd, systemd-boot and the nod binary together with the application.
The device gives a new generation a few boot attempts, boots the previously
good generation automatically when it fails before or during boot, moves the
profile back and explains the fallback. A boot-relevant change that is waiting
for a reboot is visible in status instead of being silently applied; automatic
reboot is an operator opt-in. The core mechanisms are implemented in ADR-099
(see the [upgrade path guide](../operations/upgrade-path.md)); the pending-reboot
and fallback views belong to the service/dashboard.

The "show a web page" template is the first one offered, because it needs only
an address. Technically it is a thin template over the same profile mechanism as
containers, so starting simple does not narrow the product to kiosks.

### Details that decide whether this works

- **Network:** devices without a cable need Wi-Fi data before first contact.
  It is entered while preparing the image or on the device.
- **No screen:** headless devices need another way to be recognised, such as a
  code printed on a label or bound to a single-device token.
- **The code is a label, not a secret.** It helps a person choose the right
  device. Security comes from the token, the device key and the confirmation.
- **The image is the root of trust.** It contains the keys the device will obey.
  A manipulated image defeats everything after it, so the user's own signing
  application must verify the image or add the keys locally.
- **Waiting:** first installation can take longer than ten minutes on a slow
  connection. Progress must be visible, and the time must be measured before it
  is advertised.

### Later stages

| Moment | What nod offers next |
|---|---|
| A base-system update | one signed NixOS closure brings application, nod, kernel, initrd and bootloader together; automatic boot fallback, a visible pending-reboot state and opt-in automatic reboot |
| A second machine | groups, and a release for both |
| A second person | roles; the approver differs from the requester |
| A first customer site | update windows, test and production groups |
| A first audit | evidence report, export of the signed history |
| Company-wide rules | central policy, single sign-on, own keys and coordinator |

## How this carries what nod becomes

Fleet management is only one capability in the
[long-term vision](nix-augmentation.md#vision). The journeys therefore use
concepts that later capabilities can join without a new mental model: every
capability adds either something a release contains, evidence shown before
approval, or something that can be restored afterwards.

| Later capability (all proposed) | Where the user meets it | Relevant from |
|---|---|---|
| Update automation | "An update is available", as a prepared release | individual |
| Checkpoints and recovery | "Undo" also covers declared data, not only the system | individual |
| Remote environments, shared stores | the same builds and tools on every machine | individual, team |
| Impact analysis, static analysis | a warning in the plan before approval | team |
| Pre-rollout verification | "Tested in a copy first" next to the approve button | team |
| Agent operations | an agent prepares the release, a person confirms | team |
| Service-aware upgrades, bisect | rollout order, "which change caused this?" | team, enterprise |
| SBOM and provenance | what is inside and where it was built, per release | device maker, enterprise |
| Attested secrets, node attestation | a device gets secrets only in a known state | device maker, enterprise |
| Trust domains, delegation, offline operation | separate customers, sites and disconnected networks | MSP, enterprise |

Consequences for today:

- The UI is organised around releases and systems, not around deployment
  commands.
- The approval view needs an open list of evidence, so new checks can appear
  without redesign.
- "Device" is a kind of system. Data models must not assume that every system is
  a kiosk or belongs to a hosted customer.

## Proof

- A person without Nix knowledge completes entrance B unaided.
- A NixOS user reaches a read-only plan through entrance A without changing the
  system.
- A test moves one setup from individual to team to separate approver, and from
  hosted to self-hosted, while keeping device identities and history
  (hosted-to-self-hosted history export/import is a 2027-01-02 product
  commitment, not yet implemented; required before this claim).

## Open questions

1. ~~What does a device without screen and label show or do to be recognised?~~
   **Resolved 2026-12-31 (DEC-6 screenless decision):** provisioning/Entrance
   A devices get a host-bound single-device token via
   `enrollment.token_file` and activate immediately with no recognition step.
   Image devices always use a batch token and write
   `nod-enroll: state=<state> code=<ABCDEF> label="<label>" node=<first 12 hex>
   expires=<rfc3339>` to `/dev/console` (ttyS0+tty1), the journal and the
   non-secret status file `<state>/enrollment-status.json` (also exposed as an
   `enrollment_local_state` event); LED/QR/local page/audio/printed label and
   the dashboard live outside core and read that status file or the device
   list operation. A screenless device with no output at all is onboarded one
   at a time: exactly one new pending entry appears with `first_seen_at` at
   boot and is accepted by node id, never by the display code. The code remains
   a human label, not a credential.
2. ~~Which entrance does the website lead with, given that A brings
   recommendation and B brings revenue?~~ **Resolved 2027-01-02 (product
   decision, delegated by the maintainer; see
   [product plan § Product
   decisions](product-plan.md#product-decisions-2027-01-02)):** the public
   website leads with Entrance B (device makers and teams that manage devices
   without Nix knowledge) with the self-repair message once those parts are
   implemented; existing NixOS users get a clearly visible secondary Entrance A
   linking to the CLI, docs and self-hosted quickstart. Public claims remain
   gated by implemented features; revisit after M3.3 conversations if evidence
   contradicts.
3. ~~Does history move from hosted to self-hosted in full, including
   signatures?~~ **Resolved 2027-01-02 (product decision, delegated by the
   maintainer):** yes — no lock-in includes history. Signed audit-chain entries
   and rollout history must be exportable in a documented, versioned,
   self-verifying format and importable into self-hosted nod; customer-held
   signatures stay valid (no service re-signing); the service may store/serve
   but must not be the sole holder. Core owns the format and verifier; it must
   be specified implementation-ready and implemented before any self-hosted/exit
   claim (M4.3). Not implemented today.
