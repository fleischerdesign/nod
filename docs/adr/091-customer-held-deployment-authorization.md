# ADR-091: Customer-Held Deployment Authorization

- **Status:** Accepted — implemented (unreleased)
- **Date:** 2026-12-31 (proposed 2026-12-30)
- **Accepted:** 2026-12-31 by maintainer direction; implemented on `develop`
  (unreleased local commits, 2027-01-01)
- **Deciders:** maintainers
- **Refines:** ADR-068 (remote trust and authority), ADR-079 (signed pull permits)
- **Related:** ADR-064 (identity), ADR-069 (self-hosted boundary), ADR-078 (rollout authority), ADR-084 (store-path distribution), [ADR-092](092-remote-device-enrollment.md), [ADR-100](100-trusted-builder-operation-and-build-location.md) (trusted-builder operation and build location, DEC-3), [customer-held-deployment-authority.spec.md](../spec/customer-held-deployment-authority.spec.md)
- **CFG-5b-1 note (2027-01-02, implemented off by default on `develop`):**
  apply-side Policy v2 uses the existing
  `GitOpsPlan.plan_hash`, which covers the optional `config_gate` binding
  (`gate_digest`, `base_revision`, `revision`, `base_unverified`). The
  documented gate evidence convention is `{name: "config_gate",
  status: "passed", detail: <gate_digest>}` (plus that plan binding); no
  ADR-091 wire field is added in CFG-5b-1 (deferred to CFG-5b-2). Trigger:
  maintainer direction 2027-01-01 (autonomous roadmap execution; own
  operations: existing nixfiles fleet) — recorded as maintainer direction,
  not as a verified need; nixfiles use of Policy v2/approvals/apply gate
  unverified; maintainer continued autonomous execution 2027-01-02; no new
  ADR for that slice.

## Context

A hosted coordinator should be able to schedule rollouts without being able to
decide what runs on a customer's device. nod 7.1.1 cannot express this:

- `accept_gitops_permit` requires the authenticated peer to equal
  `permit.signer`, and `check_authority_signer` requires that signer to be the
  configured coordinator. Whoever operates the coordinator can therefore
  authorize any closure.
- The coordinator allocates `authority_epoch` and `sequence` and signs with a
  default validity of 300 seconds. A customer cannot reasonably sign permits in
  advance, least of all for devices that are offline.
- Automatic rollback of a pull target is a second permit issued by the
  coordinator. The pull worker itself only records the health failure.
- Permits are not the only way in. The node protocol also carries capability
  requests, policy, trust and revocation updates, desired state and build
  leases.

## Decision

### 1. Two signatures with two meanings

Keep the coordinator-signed permit unchanged in purpose: it schedules *when* a
target acts. Add a customer-signed release authorization that decides *what* may
run. A target in this mode needs both.

`ReleaseAuthorization` (normative fields, canonical JSON and error codes are in
the [specification](../spec/customer-held-deployment-authority.spec.md)):

| Field | Purpose |
|---|---|
| `schema_version` | document version (`1`) |
| `authorization_id`, `nonce` | identity of the document |
| `release` | customer-controlled counter, strictly increasing per release |
| `revision` | source revision, informational |
| `entries[]` | unique `target_host`, `closure`, `closure_digest`; bounded |
| `actions` | permitted non-empty subset of `switch`, `test`, `boot` |
| `tenant`, `trust_domain` | existing bindings |
| `issued_at`, `expires_at` | validity timestamp pair; signer selects days |
| `signatures[]` | signer/algorithm/signature entries over domain-separated canonical JSON |

One document covers a whole release, so a customer signs once per release rather
than once per device. The canonical format carries explicit algorithm ids and a
list of signer entries. Version 1 accepts Ed25519 only and exactly one
authorized signature entry; unknown algorithms, unknown fields and additional
version-1 signature entries fail closed. P-256/phone hardware keys and
multi-signature or threshold policies are additive later without changing the
version-1 wire shape.

The authorization travels with the permit under a new optional protocol feature
(proposed `release-authorization-v1`). Permits reject unknown fields today, so
this is a wire change and old peers must be refused before side effects.

Validity is expressed to the customer in days: default 30 days, selected by the
signing application and bounded by local policy (`max_validity_days`, default
30). It must cover the expected offline window. Expiry is enforced at acceptance
and again before activation; a policy may cap it lower, and a signer may always
choose a shorter validity.

### 2. Target verification

With authorization required, a target accepts a permit only if all existing
ADR-079 checks pass and additionally:

1. an authorization is present, unexpired and correctly signed;
2. its algorithm is accepted version 1 (`ed25519`) and it has exactly one
   signature entry whose signer is in the locally configured authorization key
   set;
3. tenant and trust domain match;
4. an entry matches the local host, closure and digest, and permits the action;
5. `release` is not lower than the highest release this target has accepted.

Equal release numbers are allowed for retries and late catch-up only when they
name the same target binding (host, closure, digest, actions); a different
release at the same number is a conflict. A deliberate downgrade is a new
release number that points to an older closure. The highest accepted release is
persisted before activation.

The worker repeats these checks before activation, as it already does for the
permit.

### 3. Rollback becomes a local decision

In customer-held mode, when activation ends in a failing health verdict
(`Degraded`) the target itself returns to the closure that ran before the
activation. Local rollback is enabled by default, requires no new signature or
coordinator, and works offline. It is a local target decision; remote rollback
permits are refused in this mode so a compromised coordinator cannot force
devices back to an older, vulnerable version.

Other (non-customer-held) modes keep the existing coordinator-signed rollback
behaviour unchanged in this milestone; changing their default is deferred.

Losing contact with the coordinator after activation is not an unhealthy verdict
by default. Offline devices keep running, and optional local service/health
checks remain separate from coordinator reachability.

### 4. Close every other remote path

| Remote path | Behaviour when authorization is required |
|---|---|
| Permit `switch`/`test`/`boot` | needs a valid authorization |
| Permit `rollback` | refused |
| `exec.status`, `exec.health`, `exec.probe`, `exec.generations`, `exec.events` | allowed, still subject to policy |
| All other capabilities, including `exec.activate`, `exec.rollback`, `exec.command`, `provider.run`, `git.sync`, `source.import` | refused remotely |
| Policy update | signer must be an authorization key |
| Trust-anchor update and revocation list | signer must be an authorization key |
| Desired state and leases | may be recorded, must never cause activation |
| Build leases | refused; such a device is not a builder |
| Unknown or future message or capability | refused |

The list is closed and enforced before policy evaluation. Policy can narrow it
but not widen it. Capabilities invoked locally by the pull worker are unaffected.
All other existing and future message paths are refused fail-closed, and the
pinned coordinator is accepted only as a restricted delivery/scheduling peer,
not as a trust anchor. The normative enumeration and tests are in the
specification.

### 5. Configuration

- Customer-held mode is an explicit, off-by-default value of the existing
  `[authority]` configuration: `authority.kind = "customer_held"` (proposed new
  `AuthorityKind` variant; existing `platform`, `coordinator` and `local_gitops`
  behave as before). It requires at least two distinct authorization keys
  (primary plus offline backup at setup; bounded in the specification) and a
  coordinator node id used as scheduler/delivery peer.
- Authorization keys are separate from node identity keys and from trust
  anchors. Validation fails if the coordinator's node id is an authorization key
  or a trust anchor on that device, and rejects overlap between authorization
  keys and configured node identities/anchors.
- Today a peer is accepted only if it is a trust anchor or a registered node.
  This mode accepts the pinned coordinator as a delivery peer without making it
  a trust anchor, with its paths limited by section 4.
- Validation fails if the device also runs a local GitOps coordinator or
  integration reconciliation, enables build/builder or other remote paths
  outside the closed list, or has an invalid/overlapping key set.
- The key set is part of the deployed system. Changing it, or turning the mode
  off, requires a release authorized by a current key, or local root access.
- Strict configuration and matching NixOS module options are specified in the
  specification; unknown fields fail validation.

### 6. Keys and signing

- Signing happens in software the customer runs, not in a page served by the
  hosted service. Such a page could change what is signed. The first signing
  surface is a local CLI/reference signer plus a small desktop-oriented local
  signing application; a phone wallet is deferred.
- Two customer keys are created at setup: a primary key and an offline backup
  key. Backup storage and guidance are documented. Rotation and recovery use a
  normal authorization signed by a current primary or backup key; there is no
  automatic hosted signing. If all keys are lost, devices must be re-provisioned
  physically. The service has no recovery path, because that would be a
  backdoor.
- The signer must obtain digests from a builder the customer trusts. That
  builder signs a release statement containing the summary, targets and
  digests. The signing application verifies that statement, displays only its
  content, and signs exactly those digests. The hosted service cannot substitute
  the statement. The operator, isolation and quota model for customers without
  their own builder is decided in
  [ADR-100](100-trusted-builder-operation-and-build-location.md) (DEC-3
  resolved 2027-01-02): the builder is customer-appointed, a customer-owned
  builder/CI is the default and preferred route, a customer without one uses
  one dedicated single-customer builder per pilot, and no shared multi-tenant
  build farm is offered now.
- The first installation is the root of trust. The customer's own tool must
  verify the image or insert the authorization keys locally, because a
  manipulated image could contain foreign keys.
- A managed mode in which the service holds deployment authority may be offered
  later only as an explicit opt-in with permanent UI disclosure; it is not part
  of the customer-held default in this milestone.

## Consequences

- A compromised coordinator cannot activate an unauthorized closure or replay an
  older release on a target that has already accepted a newer one.
- It can still withhold or delay updates, read status and metadata, and choose
  when an authorized release runs. Alerting must not depend on it alone.
- Offline devices can catch up as long as the authorization is still valid.
  Validity must exceed the expected offline time.
- Rollback on a failing health check no longer needs a reachable coordinator in
  customer-held mode.
- A purely browser-based product is not possible with this guarantee. Users
  without a CLI need the small local signing application.
- A release document reveals the names of all targets it lists to each of them.
- Emergency remote commands through the hosted service are not available.
- Existing self-hosted and other non-customer-held deployments are unchanged by
  default; customer-held mode requires explicit configuration and key
  provisioning.
- Implemented (unreleased on `develop`, 2027-01-01) with the proof plan run
  in the Rust unit/integration tests, CLI signing tests and the two-VM
  `vm-authority` check (recorded in the
  [verification matrix](../verification-matrix.md)). The normative contracts,
  schemas, state versions, error codes, operations, migration notes and proof
  plan live in the
  [specification](../spec/customer-held-deployment-authority.spec.md).
  Implementation alignment: `pull-permits.json` stays schema v2 with
  authorization documents stored in `release-authorizations.json`; local
  rollback state stays in `pull-local-rollback.json`; the coordinator loads
  customer authorizations from `[gitops] release_authorizations_dir`.
  DEC-3 (operated trusted-builder location/isolation) was resolved 2027-01-02
  by [ADR-100](100-trusted-builder-operation-and-build-location.md) without
  changing this contract; signing GUI/desktop application, hosted UI,
  provisioning and physical-hardware proof remain outside this core
  implementation.

## Rejected alternatives

- **Relay customer-signed permits unchanged.** Epoch, sequence and the short
  expiry belong to rollout scheduling, so the customer would have to sign
  online for every attempt.
- **Reuse approval assertions (ADR-068).** They approve a capability and plan
  hash, are single-use and are checked against trust anchors. They bind neither
  a closure digest nor a release order.
- **Restrict the coordinator by policy only.** Policy cannot distinguish an
  authorized closure from a malicious one.
- **Verify signed Git commits on the device.** The device would need to evaluate
  the flake, which conflicts with small and offline targets.
- **Threshold signatures for the first slice.** The wire format carries a list
  and explicit algorithms so threshold verification can be added later without
  breaking it; version 1 still requires exactly one signature entry.
- **Hosted signing or hosted key recovery.** Both let the service authorize or
  recover deployment authority, defeating the guarantee.

## Proof required before acceptance as implemented

- Normative negative tests for every row in section 4, including unknown
  messages and capabilities.
- Tests for replay, downgrade, equal-release conflict, expiry, wrong target,
  wrong digest, wrong action/binding, unknown fields/algorithms, unauthorized
  signer, crash between accepting and activating a release, and state
  corruption/backup handling.
- Signing workflow tests: builder statement tamper/unknown builder, hosted
  service substitution refused, private keys never exposed, backup-key rotation
  and recovery, lost-key re-provisioning guidance.
- An adversarial VM test in which the coordinator key is fully compromised.
- A VM test in which a failing release rolls back locally while the coordinator
  is unreachable.

**Implementation evidence (unreleased, 2027-01-01):** unit and integration
tests cover the closed-path table, document validation/golden vectors,
ordering/replay/conflict, crash/state corruption and signing workflow;
`tests/authority_cli.rs` covers status/verify/keygen/sign/statement-sign and
private-key non-exposure; `tests/nixos/vm-authority.nix` runs the two-VM
adversarial coordinator and offline local-rollback proof (unsigned/missing,
wrong digest/target/action, unauthorized signer, closed capabilities, build
lease, non-authorization policy/trust/revocation updates and unknown message
refused with no activation; authorized release 1 activates; release 2 degrades
and rolls back locally while the control link is down; replay/downgrade/
conflict/duplicate and private-key scans pass). Exact commands/results are in
the [verification matrix](../verification-matrix.md).

## Open questions

The original protocol questions are resolved by the decisions above:
local rollback defaults on in customer-held mode; coordinator contact loss is
not unhealthy by default; validity defaults to 30 days with policy caps; v1 is
Ed25519-only with explicit algorithm ids; and multiple signatures fit the wire
format while v1 accepts exactly one. These are detailed in the specification.

Remaining open items:

1. Future multi-signature/threshold policy, P-256/phone hardware keys, HSM/key
   services and a phone signing application (additive after validation).
2. Managed mode (service holds deployment authority): later explicit opt-in with
   permanent UI disclosure; not implemented or specified here.
3. Revisiting local rollback as a default for non-customer-held pull targets
   after the first customer-held implementation.

DEC-3 (who operates the trusted builder for customers without their own
builder) is resolved by
[ADR-100](100-trusted-builder-operation-and-build-location.md) (product
decision 2027-01-02, delegated by the maintainer): customer-appointed trusted
builder; customer-owned builder/CI is the default and preferred route; a
customer without one uses one dedicated single-customer builder per pilot, not a
shared multi-tenant build farm; an operated cache is allowed without replacing
builder trust. The trusted-builder statement contract, wire formats, schemas and
existing code are unchanged.
