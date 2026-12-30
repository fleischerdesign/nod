# ADR-091: Customer-Held Deployment Authorization

- **Status:** Proposed — not implemented; requires maintainer acceptance
- **Date:** 2026-12-30
- **Deciders:** maintainers
- **Would refine:** ADR-068 (remote trust and authority), ADR-079 (signed pull permits)
- **Related:** ADR-064 (identity), ADR-069 (self-hosted boundary), ADR-078 (rollout authority), ADR-084 (store-path distribution), [ADR-092](092-remote-device-enrollment.md), [customer-held-deployment-authority.spec.md](../spec/customer-held-deployment-authority.spec.md)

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

`ReleaseAuthorization` (illustrative fields):

| Field | Purpose |
|---|---|
| `authorization_id`, `nonce` | identity of the document |
| `release` | customer-controlled counter, strictly increasing per release |
| `revision` | source revision, informational |
| `entries[]` | `target_host`, `closure`, `closure_digest`; bounded |
| `actions` | permitted subset of `switch`, `test`, `boot` |
| `tenant`, `trust_domain` | existing bindings |
| `issued_at`, `expires_at` | validity in days, not seconds |
| `signer`, `signature` | customer authorization key over canonical JSON |

One document covers a whole release, so a customer signs once per release rather
than once per device.

The authorization travels with the permit under a new optional protocol feature.
Permits reject unknown fields today, so this is a wire change and old peers must
be refused before side effects.

### 2. Target verification

With authorization required, a target accepts a permit only if all existing
ADR-079 checks pass and additionally:

1. an authorization is present, unexpired and correctly signed;
2. its signer is in the locally configured authorization key set;
3. tenant and trust domain match;
4. an entry matches the local host, closure and digest, and permits the action;
5. `release` is not lower than the highest release this target has accepted.

Equal release numbers are allowed so retries and late catch-up work. A deliberate
downgrade is a new release number that points to an older closure. The highest
accepted release is persisted before activation.

The worker repeats these checks before activation, as it already does for the
permit.

### 3. Rollback becomes a local decision

When activation in this mode ends in a failing health verdict, the target itself
returns to the closure that ran before the activation. No permit or signature is
needed, because that closure was already installed or authorized.

Remote rollback permits are refused in this mode. Otherwise a compromised
coordinator could force devices back to an older, vulnerable version.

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

### 5. Configuration

- Authorization is an explicit, off-by-default setting next to `[authority]`
  with a non-empty key set. Existing setups keep their behaviour.
- Authorization keys are separate from node identity keys.
- Validation fails if the coordinator's node id is an authorization key or a
  trust anchor on that device.
- Today a peer is accepted only if it is a trust anchor or a registered node.
  This mode needs a way to accept the pinned coordinator as a delivery peer
  without making it a trust anchor.
- Validation fails if the device also runs a local GitOps coordinator or
  integration reconciliation, since those act on a repository outside this check.
- The key set is part of the deployed system. Changing it, or turning the mode
  off, requires a release authorized by a current key, or local root access.

### 6. Keys and signing

- Signing happens in software the customer runs, not in a page served by the
  hosted service. Such a page could change what is signed.
- At least two keys are recommended, one of them kept offline. If all keys are
  lost, devices must be re-provisioned physically. The service has no recovery
  path, because that would be a backdoor.
- The signer must obtain digests from a builder the customer trusts. Signing a
  digest that only the hosted service built and reported gives no protection.
- What the signer sees must come from a statement signed by that builder, not
  from the hosted service.
- The first installation is the root of trust. The customer's own tool must
  verify the image or insert the authorization keys locally, because a
  manipulated image could contain foreign keys.

## Consequences

- A compromised coordinator cannot activate an unauthorized closure or replay an
  older release on a target that has already accepted a newer one.
- It can still withhold or delay updates, read status and metadata, and choose
  when an authorized release runs. Alerting must not depend on it alone.
- Offline devices can catch up as long as the authorization is still valid.
  Validity must exceed the expected offline time.
- Rollback on a failing health check no longer needs a reachable coordinator.
- A purely browser-based product is not possible with this guarantee. Users
  without a CLI need a small local signing application.
- A release document reveals the names of all targets it lists to each of them.
- Emergency remote commands through the hosted service are not available.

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
- **Threshold signatures.** Useful later, unnecessary for the first slice.

## Proof required before acceptance as implemented

- Negative tests for every row in section 4, including unknown messages.
- Tests for replay, downgrade, expiry, wrong target, wrong digest and crash
  between accepting and activating a release.
- An adversarial VM test in which the coordinator key is fully compromised.
- A VM test in which a failing release rolls back while the coordinator is
  unreachable.

## Open questions

1. Should local rollback become the default for all pull targets? This ADR
   limits it to the new mode to avoid changing existing behaviour.
2. Should losing contact with the coordinator after activation count as
   unhealthy? Local unit checks do not notice a release that breaks networking.
3. What default validity suits devices that are offline for weeks?
4. Which signature algorithms are allowed? nod uses Ed25519, while the secure
   hardware of common phones may support only other algorithms such as P-256.
   This must be checked before the format is fixed, because it decides whether a
   phone key can be hardware-bound.
5. Can an enterprise require several signatures without a later format break? The
   first version could carry a list of signatures and accept exactly one.
