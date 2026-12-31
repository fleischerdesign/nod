# ADR-092: Remote Device Enrollment

- **Status:** Accepted — 2026-12-31; implementation specification in [remote-enrollment.spec.md](../spec/remote-enrollment.spec.md)
- **Date:** 2026-12-31
- **Deciders:** maintainers
- **Refines:** ADR-064 (node protocol and identity), ADR-069 (coordinator worker)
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
response. Existing local `enrollment.token_file` enrollment keeps its current
behaviour and is independent of the coordinator registry.

### 2. Limited session for unknown devices

A device connects outbound to the pinned coordinator and completes the normal
key handshake. If its key is unknown or pending, the session permits exactly one
exchange: enrollment. Every other message is refused and the session closes
afterwards. Only the enrollment exchange is allowed before a device is active.

### 3. Present the token itself

The request carries the complete signed token instead of only its id. The
session is encrypted and bound to the pinned coordinator key, so the token is not
exposed to relays. This is a wire change under a new optional protocol feature;
old peers that do not negotiate it are refused before any side effect.

The coordinator checks, in this order and before writing state: size and rate
limits, its own token signature, expiry, tenant and trust domain, revocation,
remaining uses, request signature, that the request key equals the session key,
and nonce. Token and message signatures use explicit domain separation;
the format is specified in the implementation specification.

### 4. Consume atomically, retry safely

Consumption and node registration are one durable, atomic state change in a
private coordinator registry. If the response is lost, the same key presenting
the same token receives an equivalent response and no further use is counted. A
different key counts as a new use. A crash before the durable write leaves no
state; a crash after it leaves the consumed state, which the retry recovers.

### 5. Token kinds and re-enrollment

- **Single-device token (default):** one use, optionally bound to a device name.
  The device becomes active immediately on redemption.
- **Batch token:** an explicit maximum number of uses and expiry. Devices are
  registered as *pending* and receive no active status or authority until an
  operator accepts them. A signed pending acknowledgement lets the device keep
  its display code and retry with backoff.
- **Re-enrollment/rekey token:** a single-device token explicitly bound to the
  old device node id and host name. It never silently overwrites an active key:
  the new key stays pending, the old key remains active, and operator acceptance
  atomically revokes or replaces the old key. A revoked key cannot be enrolled
  again. Rejecting or letting the pending replacement expire leaves the old key
  active.

A token in an image must be a batch token, because anyone holding the image can
read it.

### 6. Names, pending devices and display codes

A bound token determines the name. Batch devices receive a name derived from
their node id until an operator assigns one. An active name is never silently
taken over; replacing a device uses the explicit re-enrollment token above.

Unaccepted pending devices expire after a default of 24 hours, configurable in
the coordinator configuration within 1 hour to 30 days. Cleanup deterministically
marks and removes expired pending devices from the pending list; an operator can
accept or reject earlier.

The device sends a random 6-character display code from an unambiguous alphabet,
generated locally and rate-limited, together with a device-supplied label. The
coordinator displays the code with the label, node id and first-seen time so an
operator can recognise the right pending device. The code is only a human label:
it is never identity or proof and cannot authorize anything.

At acceptance the operator assigns an existing NixOS configuration or profile
(and host name when needed). No configuration is generated automatically in this
first slice; the host-side profile module is M2.3 (ADR-097) while
configuration/profile resolution and generation stay CFG-3/M3.1. Enrollment
never grants deployment authority.

### 7. Enrollment grants no deployment authority

Enrollment tells the coordinator who a device is. It must not install trust
anchors or authorization keys on the device. Under ADR-091 those come from the
image or the deployed system.

### 8. Operator surface

Issuing, listing and revoking tokens and accepting or rejecting devices are
catalog operations with policy and audit. Issuing returns a credential and is
therefore not exposed over MCP. Listing exposes metadata only, never token
material. Token contents never appear in logs, events, metrics or audit entries.

## Consequences

- Devices can be onboarded without an inbound port and without copying keys.
- One-time use holds across the fleet, not only on one device.
- The coordinator must be reachable for enrollment. Offline sites keep the
  existing local token file.
- The registry becomes security-relevant state that needs backup, together with
  the coordinator identity key.
- A compromised coordinator can register rogue devices or reject real ones.
  Under ADR-091 it still cannot deploy unauthorized closures to real devices.
- A pending device needs its own NixOS configuration before it can be a rollout
  target, because permits match on the host name; the operator assigns one at
  acceptance in this slice.
- Display codes and device labels help an operator pick the right pending
  device, but they do not authenticate it.

## Rejected alternatives

- **Trust on first use without a token.** Anyone who reaches the coordinator
  could register devices.
- **Keep consumption on the device.** This cannot enforce one-time use.
- **Shared fleet key in the image.** One extracted image would impersonate every
  device, and revocation would affect all of them.
- **Require TPM attestation.** Valuable later, but it would exclude common
  hardware.
- **Let a new key overwrite an active host name from a plain token.** Silent
  replacement hides a stolen token or key; re-enrollment is explicit, bound and
  accepted by an operator.
- **Use the display code as a secret or proof.** It is shown on screen and in
  lists; it can only help a person recognise a device.

## Proof required before acceptance as implemented

- Tests for replay, concurrent redemption, expiry, revocation, wrong tenant,
  wrong trust domain, wrong coordinator/pin, exhausted uses and a crash around
  consumption.
- A test that an unknown or pending device can send nothing except one
  enrollment request per session.
- A test that a retry after a lost response does not consume another use.
- Tests for pending acceptance, rejection, expiry cleanup and display-code
  validation, including that a matching display code never authorizes.
- Tests for re-enrollment: binding to the old node/host, pending replacement,
  atomic acceptance and revocation of the old key, and the negative cases.
- A NixOS VM test that enrolls a new device through a relay without an inbound
  port.

## Open questions

Resolved by acceptance (2026-12-31):

1. Pending devices stay registered for 24 hours by default (configurable
   1 hour to 30 days); expired pending devices are rejected and removed from
   the pending list by cleanup.
2. The device sends a random 6-character display code generated locally and
   rate-limited; it is a human label only, never identity or proof.
3. Reimaging a known device requires a new token explicitly bound to the old
   device/host name; the replacement is pending until operator acceptance and
   the old key is revoked on acceptance.

Follow-up items that do not block acceptance (screenless display-code UX,
hardware attestation, operator configuration/profile assignment details and the
backup/restore procedure) are listed in
[remote-enrollment.spec.md](../spec/remote-enrollment.spec.md).
