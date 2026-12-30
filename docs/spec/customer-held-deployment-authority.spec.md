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

### Signing experience

Signing should feel like confirming a payment in a banking app: a request
arrives, the person reads a short summary and confirms with a fingerprint.

The summary shows, in this order: what changes in plain language, which and how
many systems, results of available checks, who prepared the release, and whether
it can be undone. Closure digests are available as detail.

**A signature protects only what the person can verify.** The summary must
therefore not come from the hosted service. A builder the customer trusts signs
a release statement containing the summary, targets and digests. The signing
application verifies that statement, displays only its content and signs exactly
those digests.

One mechanism serves all sizes:

| Stage | Who confirms | Key location |
|---|---|---|
| Self-hosted individual | nobody separately; the own coordinator is the authority | existing node identity |
| Hosted individual | the person | phone or CLI, plus a backup key |
| Team | a colleague other than the author | one key per person |
| Device maker | release manager; builds are prepared by CI | phone, hardware token |
| Enterprise | defined roles; later several signatures | hardware security module or own key service |

Rules:

- Signing never happens automatically in the hosted service. A customer may run
  an automatic signer in their own CI, limited by policy to chosen groups, and
  accepts that this CI then holds deployment authority.
- One confirmation covers a whole release. Too many prompts train people to
  confirm blindly.
- Unusual releases stand out: many systems at once, a downgrade, or a change to
  the authorization keys.
- An urgent fix uses the same path with a shorter summary, not a bypass.
- Losing a phone is an ordinary event: revoke its key with a second key and add
  a new one through a normal release.

Limits to state openly: the publisher of the signing application could ship a
malicious version. Open source, reproducible builds and independent signing
tools reduce this risk but do not remove it.

A *managed* mode without a customer key may be offered as an easier start. The
service then holds deployment authority, and the UI must say so permanently.
Switching to customer-held keys later is a normal release.

## Delivery phases and proof strategy

1. **ADR:** review and accept or revise ADR-091.
2. **Verification:** authorization check, release ordering and closed remote
   paths, with a negative test for each path.
3. **Signing workflow:** customer-side signing, rotation and recovery.
4. **Adversarial VM test:** a fully compromised coordinator cannot activate an
   unsigned closure; an authorized rollout and automatic rollback still work.

## Risks and open product decisions

Protocol questions are listed in ADR-091. Product decisions that remain:

- Is the first signing application for phones or desktops? A phone fits the
  confirmation flow best; a CLI is needed in either case.
- Who operates the trusted builder for customers who have none?
- How is a customer guided to create and store the offline backup key?
