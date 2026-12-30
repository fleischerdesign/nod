# ADR-092: Remote Device Enrollment

- **Status:** Proposed — not implemented; requires maintainer acceptance
- **Date:** 2026-12-30
- **Deciders:** maintainers
- **Would refine:** ADR-064 (node protocol and identity), ADR-069 (coordinator worker)
- **Related:** ADR-065 (Iroh transport), ADR-068 (remote trust), [ADR-091](091-customer-held-deployment-authorization.md), [remote-enrollment.spec.md](../spec/remote-enrollment.spec.md)

## Context

ADR-064 defines signed one-time enrollment tokens and the wire messages
`EnrollmentRequest` and `EnrollmentResponse`. In 7.1.1 the lifecycle is only
local:

- the daemon redeems `enrollment.token_file` against its own registry;
- no command issues a token;
- the node protocol server has no handler for the enrollment messages;
- used tokens are recorded on the redeeming node, so nothing prevents the same
  token from being redeemed on several devices;
- the request carries only `token_id`, which does not prove that the sender
  holds the token.

A new device therefore cannot make itself known to a coordinator.

## Decision

### 1. The coordinator is the enrollment registry

The coordinator issues tokens, stores their state and is the only place where a
token is consumed. A device keeps its own record as a cache of the signed
response.

### 2. Limited session for unknown devices

A device connects outbound to the pinned coordinator and completes the normal
key handshake. If its key is unknown, the session permits exactly one exchange:
enrollment. Every other message is refused and the session closes afterwards.

### 3. Present the token itself

The request carries the complete signed token instead of only its id. The
session is encrypted and bound to the pinned coordinator key, so the token is not
exposed to relays. This is a wire change under a new optional protocol feature.

The coordinator checks, in this order and before writing state: size and rate
limits, its own token signature, expiry, tenant and trust domain, revocation,
remaining uses, request signature, that the request key equals the session key,
and nonce.

### 4. Consume atomically, retry safely

Consumption and node registration are one durable state change. If the response is
lost, the same key presenting the same token receives an equivalent response and
no further use is counted. A different key counts as a new use.

### 5. Token kinds

- **Single-device token (default):** one use, optionally bound to a device name.
  The device becomes active immediately.
- **Batch token:** an explicit maximum number of uses and expiry. Devices are
  registered as *pending* and receive nothing until an operator accepts them.

A token in an image must be a batch token, because anyone holding the image can
read it.

### 6. Names

A bound token determines the name. Batch devices receive a name derived from
their node id until an operator assigns one. An active name is never silently
taken over; replacing a device uses the existing explicit re-enrollment path.

### 7. Enrollment grants no deployment authority

Enrollment tells the coordinator who a device is. It must not install trust
anchors or authorization keys on the device. Under ADR-091 those come from the
image or the deployed system.

### 8. Operator surface

Issuing, listing and revoking tokens and accepting or rejecting devices are
catalog operations with policy and audit. Issuing returns a credential and is
therefore not exposed over MCP. Token contents never appear in logs, events,
metrics or audit entries.

## Consequences

- Devices can be onboarded without an inbound port and without copying keys.
- One-time use holds across the fleet, not only on one device.
- The coordinator must be reachable for enrollment. Offline sites keep the
  existing local token file.
- The registry becomes security-relevant state that needs backup.
- A compromised coordinator can register rogue devices or reject real ones.
  Under ADR-091 it still cannot deploy unauthorized closures to real devices.
- A pending device needs its own NixOS configuration before it can be a rollout
  target, because permits match on the host name.

## Rejected alternatives

- **Trust on first use without a token.** Anyone who reaches the coordinator
  could register devices.
- **Keep consumption on the device.** This cannot enforce one-time use.
- **Shared fleet key in the image.** One extracted image would impersonate every
  device, and revocation would affect all of them.
- **Require TPM attestation.** Valuable later, but it would exclude common
  hardware.

## Proof required before acceptance as implemented

- Tests for replay, concurrent redemption, expiry, revocation, wrong tenant,
  wrong coordinator, exhausted uses and a crash around consumption.
- A test that an unknown device can send nothing except an enrollment request.
- A test that a retry after a lost response does not consume another use.
- A NixOS VM test that enrolls a new device through a relay.

## Open questions

1. How long do unaccepted pending devices stay registered?
2. Should the device send a random display code with its request, so an operator
   can match it with the code on its screen? The code would be a label for
   humans, never a proof of identity.
3. Should reimaging a known device need a new token bound to its old name?
