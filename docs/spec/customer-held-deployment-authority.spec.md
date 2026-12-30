# nod — Customer-Held Deployment Authority Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-30
> **Related:** [product plan](../architecture/product-plan.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md),
> [pull permits](gitops-pull-permits.spec.md),
> [coordinator authority](coordinator-authority-and-harness.spec.md),
> [trust domains and delegation](trust-domains-and-delegation.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md).

## Context and motivation

Whoever can authorize a deployment effectively has root on the device. A hosted
service must be unable to deploy anything the customer has not signed, even if
the service is fully compromised.

This does not hold today for a hosted coordinator. Under ADR-079 a target
requires the authenticated peer to equal the permit signer, and with
`authority.kind = "coordinator"` that signer is the configured coordinator. Its
operator would hold deployment authority.

## Relationship to existing capabilities and specifications

Reused, not duplicated: signed permits with closure digest, epoch, sequence,
expiry and nonce (ADR-079), trust anchors and delegation grants (ADR-068), and
the coordinator offline queue (ADR-069).
[Trust domains and delegation](trust-domains-and-delegation.spec.md) covers
sharing between organisations; this direction covers an untrusted delivery
party within one organisation's fleet.

## Goals and non-goals

### Goals

1. Separate *delivery* (who transports a permit) from *authorization* (who may
   sign it).
2. A target accepts a permit from a permitted relay only with a valid signature
   from a customer-held key.
3. No other remote path bypasses that rule.
4. Automatic rollback works without a new customer signature.
5. Existing self-hosted coordinator setups keep their behaviour by default.

### Non-goals and limits

- A compromised service can still withhold or delay updates and see metadata.
  Expiry and freshness limit this; they do not prevent it.
- A signature over a digest does not prove that the build is trustworthy.
- No threshold or multi-signature scheme in the first slice.

## Design

### Protocol and verification

The candidate is an explicit authority mode in which the target checks the
connected peer against a delivery allowlist and the permit signer against a
separate authorization key set. The hosted service forwards permits as opaque
signed documents. Existing epoch, sequence, nonce and expiry checks stay.

### Trust, security, policy, approvals and audit

The ADR must close every alternative path for a delivery-only peer:

- `exec.*` requests, including `exec.command`;
- desired state and leases;
- platform policy updates, revocation lists and delegation grants;
- store trust: accepting closures must not imply permission to activate them.

Rollback targets are limited to a generation the device previously ran under
customer authorization. Audit entries record signer and delivering peer
separately.

### NixOS module and configuration

Changing the authorization key set is itself a privileged change: it requires a
deployment authorized by the current key, or local access.

## Delivery phases and proof strategy

1. **Threat model and ADR:** list every remote path that can change a device.
2. **Verification:** separate delivery and authorization checks, with negative
   tests for each path above.
3. **Signing workflow:** customer-side signing, rotation and recovery.
4. **Adversarial VM test:** a fully compromised coordinator cannot activate an
   unsigned closure; an authorized rollout and automatic rollback still work.

## Risks and open product decisions

- Where does the key live for users without a CLI: browser, hardware token or a
  small local agent? A browser UI served by the hosted service would let that
  service influence what the user signs.
- Who builds, and how does the customer verify what they sign?
- What is the recovery path after key loss that does not become a backdoor?
