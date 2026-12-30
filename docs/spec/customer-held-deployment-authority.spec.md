# nod — Customer-Held Deployment Authority Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-30
> **Related:** [product plan](../architecture/product-plan.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md) (proposed),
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
operator would hold deployment authority. Automatic rollback of a pull target
also depends on the coordinator, which issues a separate rollback permit.

## Relationship to existing capabilities and specifications

Reused, not duplicated: signed permits with closure digest, epoch, sequence,
expiry and nonce (ADR-079), trust anchors and delegation grants (ADR-068), and
the coordinator offline queue (ADR-069).
[Trust domains and delegation](trust-domains-and-delegation.spec.md) covers
sharing between organisations; this direction covers an untrusted delivery
party within one organisation's fleet.

## Goals and non-goals

### Goals

1. Separate *scheduling* (when a target acts) from *authorization* (what may
   run on it).
2. A target activates a closure only with a valid authorization from a
   customer-held key.
3. No other remote path bypasses that rule.
4. Automatic rollback works without a new customer signature and without a
   reachable coordinator.
5. Existing self-hosted coordinator setups keep their behaviour by default.

### Non-goals and limits

- A compromised service can still withhold or delay updates and see metadata.
  Expiry and freshness limit this; they do not prevent it.
- A signature over a digest does not prove that the build is trustworthy.
- No threshold or multi-signature scheme in the first slice.

## Design

The design decisions, including the closed list of remote paths, are recorded in
[ADR-091](../adr/091-customer-held-deployment-authorization.md) and are not
repeated here. In short:

- the coordinator keeps signing short-lived permits;
- a customer key signs one authorization per release, covering host, closure
  digest, action, release number and expiry;
- the target requires both and refuses releases older than the last accepted;
- rollback after a failing health check is decided on the target;
- remote paths outside a small read-only set are refused.

Schemas, error codes, state versions and module options are specified here once
the ADR is accepted.

## Delivery phases and proof strategy

1. **ADR:** review and accept or revise ADR-091.
2. **Verification:** authorization check, release ordering and closed remote
   paths, with a negative test for each path.
3. **Signing workflow:** customer-side signing, rotation and recovery.
4. **Adversarial VM test:** a fully compromised coordinator cannot activate an
   unsigned closure; an authorized rollout and automatic rollback still work.

## Risks and open product decisions

Protocol questions are listed in ADR-091. Product decisions that remain:

- What does the local signing application look like for users without a CLI?
- Who operates the trusted builder for customers who have none?
- How is a customer guided to create and store the offline backup key?
