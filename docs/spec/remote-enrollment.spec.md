# nod — Remote Enrollment Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-30
> **Related:** [product plan](../architecture/product-plan.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [identity and trust](node-protocol-identity-and-trust.spec.md),
> [device images and profiles](device-images-and-profiles.spec.md).

## Context and motivation

A freshly booted device should register itself with its coordinator. In 7.1.1
the daemon redeems a signed token from `enrollment.token_file` into its own
local registry only:

- no operator command issues tokens;
- `EnrollmentRequest`/`EnrollmentResponse` exist as wire messages, but no
  runtime handler processes them;
- the coordinator therefore does not learn about the device, and because
  consumed tokens are recorded on the node, one-time use is not enforced
  across devices.

## Relationship to existing capabilities and specifications

Reused, not duplicated: Ed25519 node identity, `EnrollmentToken` and the
enrollment registry lifecycle (ADR-064), outbound Iroh transport and TLS
fallback (ADR-065), and the coordinator node registry (ADR-069).

This direction would change one recorded limit: enrollment-token delivery and
runtime installation are out of band today. The ADR must state which part moves
into nod.

## Goals and non-goals

### Goals

1. Operators can issue, list and revoke short-lived tokens.
2. A device enrolls over an outbound connection using the existing messages.
3. The coordinator consumes each token exactly once, atomically and durably.
4. Losing the response is safe: the same key can retry the same token.
5. Local token-file enrollment keeps working for self-hosted setups.

### Non-goals and limits

- No public discovery and no inbound listener on the device.
- No trust on first use: the coordinator identity stays pinned.
- No hardware attestation; that belongs to
  [hardware and node attestation](hardware-node-attestation.spec.md).

## Design

### Protocol and state

- A not-yet-enrolled peer may use only the enrollment exchange. Every other
  message stays refused until enrollment has completed.
- The presented request must prove possession of the token, not merely name its
  `token_id`; the current request carries only the id. The ADR decides the
  wire change.
- The coordinator verifies token signature, expiry, tenant and trust domain,
  consumption, node signature and nonce before writing state.
- Hostname collisions are refused; replacement uses the existing explicit
  re-enrollment path.

### Trust, security, policy, approvals and audit

- Token issue and revocation are policy-controlled and audited.
- Token values never appear in logs, events, metrics or audit entries.
- Enrollment attempts are rate-limited and bounded.

### CLI, catalog, MCP and schemas

Operations are defined once in the catalog. Whether token issue is exposed over
MCP is an ADR decision; the proposed default is no, because the result is a
credential.

## Delivery phases and proof strategy

1. **Tokens:** issue, list and revoke, with policy and audit tests.
2. **Exchange:** coordinator handler and device client; tests for replay,
   expiry, wrong tenant, wrong pin, lost response and concurrent redemption.
3. **End to end:** NixOS VM test in which a new node enrolls through a relay
   without an inbound port.

## Risks and open product decisions

- May one token enroll a batch of devices, or strictly one device each?
- Does a new device start active, or wait for explicit operator acceptance?
- How are unique hostnames assigned to devices sharing one image?
