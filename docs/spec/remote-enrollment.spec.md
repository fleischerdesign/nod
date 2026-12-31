# nod — Remote Enrollment Specification (Accepted, M1.3 complete)

> **Status:** Accepted — implementation specification for
> [ADR-092](../adr/092-remote-device-enrollment.md) (M1.3 specification-complete,
> 2026-12-31). **No remote-enrollment implementation is claimed:** only the
> existing local `enrollment.token_file` path described under
> [Current state](#current-state) exists in 7.1.1. New names and fields marked
> *(new)* are proposed by this specification.
> **Date:** 2026-12-31
> **Related:** [product plan](../architecture/product-plan.md),
> [implementation roadmap](../architecture/implementation-roadmap.md),
> [user journeys](../architecture/user-journeys.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-068](../adr/068-remote-trust-platform-policy-approvals-and-authority.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md),
> [ADR-092](../adr/092-remote-device-enrollment.md) (accepted),
> [identity and trust](node-protocol-identity-and-trust.spec.md),
> [device images and profiles](device-images-and-profiles.spec.md),
> [machine interface](machine-interface.spec.md),
> [coordinator authority](coordinator-authority-and-harness.spec.md).

## 1. Scope, current state and terminology

### Current state

Verified against 7.1.1:

- `EnrollmentToken { token_id, tenant, trust_domain, coordinator_node_id,
  issued_at, expires_at, nonce, signature }` is signed over canonical JSON
  without `signature` and has no explicit domain-separation prefix
  (`crates/nod-domain/src/identity.rs`).
- `EnrollmentRequest` carries only `token_id` plus node id, hostname, labels,
  tenant/trust domain, nonce, issue/expiry and signature. `EnrollmentResponse`
  is a coordinator-signed response. Both messages exist in `nod-protocol`, with
  schema snapshots, but the node protocol server has no handler for them.
- The daemon redeems `enrollment.token_file` against its own local
  `EnrollmentRegistry` through `IdentityService::enroll_new`; used tokens are
  recorded locally with bounded retention (4096). Re-enrollment exists locally
  as `reenroll_replace`.
- There is no operator command to issue, list or revoke enrollment tokens and
  no coordinator enrollment registry. `nod coordinator status|nodes|queue|leases`
  read the shared, read-only coordinator snapshot (`CoordinatorSnapshot` schema
  version 1).
- Node configuration has `[enrollment]` with `token_file`,
  `coordinator_node_id`, `coordinator_addresses` and `trust_anchor`. The NixOS
  module exposes `nod.node.enrollment.*`. No `[coordinator.enrollment]` options
  or remote-enrollment catalog operations exist.

Normative terms: **MUST**, **MUST NOT**, **SHOULD** and **MAY** describe
required implementation behaviour for M2.2. Statements about existing code are
descriptive only. The coordinator worker library (ADR-069) is the core
embedding point; the future hosted API/UI/dashboard is in the separate service
repository.

### Goals

1. Operators can issue, list and revoke short-lived signed tokens, with policy
   and audit.
2. A device registers itself with its pinned coordinator over an outbound
   connection using the existing `nod-node/1` handshake and the enrollment
   message pair; no inbound port is opened on the device.
3. The coordinator is the sole token registry: each token use is consumed at
   most once across the fleet, atomically and durably, including under
   concurrent requests and crashes.
4. Losing a response is safe: the same key retrying the same token receives an
   equivalent response without consuming another use.
5. Single-device tokens activate immediately; batch and re-enrollment tokens
   leave devices pending until an operator accepts or rejects them, and pending
   devices expire deterministically.
6. Reimaging a known device requires an explicit re-enrollment token bound to
   the old device/host name; an active key is never silently overwritten.
7. Existing local `enrollment.token_file` enrollment and self-hosted setups keep
   working unchanged unless remote enrollment is explicitly enabled.
8. Enrollment never grants deployment authority and never installs trust
   anchors or authorization keys on the device.

### Non-goals and limits

- No public discovery, no inbound listener on the device and no trust on first
  use: the coordinator identity stays pinned.
- No hardware attestation, TPM/Secure Boot measurement or hardware-bound keys;
  that belongs to
  [hardware and node attestation](hardware-node-attestation.spec.md).
- No automatic NixOS configuration generation or profile resolution in this
  slice. An operator assigns an existing configuration/profile reference at
  acceptance; the M2.3 profile module (`nod.deviceProfile`, ADR-097) supplies
  typed host-profile options for hand-written configuration, not automatic
  resolution. Configuration/profile generation and resolution for accepted
  devices are CFG-3/M3.1.
- No multi-coordinator registry federation or automatic coordinator migration in
  this slice. Each coordinator is its own registry; moving a device to another
  coordinator needs a new pin/token.
- Display codes and device labels are human recognition aids, not credentials
  or identity proofs.
- Rate limiting is per node identity; a party generating fresh node keys can
  bypass per-key limits. Pending/token caps bound damage; stronger Sybil
  resistance is out of scope without attestation.

## 2. Token model

### 2.1 Kinds

| Kind | Uses | Activation | Host binding | Notes |
|---|---|---|---|---|
| `single_device` (default) | exactly 1 | active immediately on first valid redemption, unless it is a re-enrollment token | optional `host_binding` | A token with `replaces_node_id` is a **re-enrollment/rekey token**: pending replacement, old key kept active until operator acceptance. |
| `batch` | explicit `max_uses` 1..=1000 | every device registered **pending** until operator acceptance | MUST be absent | A token in an image MUST be a batch token because anyone holding the image can read it. |
| Re-enrollment | single-device token with `replaces_node_id` and `host_binding` | replacement pending until operator acceptance | required, matches active old host | Never overwrites an active key. |

### 2.2 Token document (schema version 1, new)

The remote token is a strict canonical JSON document (`deny_unknown_fields`)
with schema version 1 *(new)*:

| Field | Type / constraint |
|---|---|
| `schema_version` | `u32`, MUST be `1` *(new)* |
| `token_id` | string 1..=256; coordinator-generated 32 lowercase hex characters from 128-bit CSPRNG randomness; unique in the registry |
| `kind` | `single_device` \| `batch` *(new)* |
| `tenant` | non-empty string; existing validation |
| `trust_domain` | non-empty string; existing validation |
| `coordinator_node_id` | `NodeId` (64 lowercase hex); MUST equal the signing coordinator key and the device's pin |
| `issued_by` | string 1..=256 *(new)*; operator principal display id in existing form (`user:<name>`, `agent:<name>`, `platform:<tenant>/<subject>`, `node:<hex>`); attested by the token signature but not an authority proof |
| `issued_at` | RFC 3339 UTC timestamp |
| `expires_at` | RFC 3339 UTC timestamp; `expires_at > issued_at`; lifetime 300..=2,592,000 seconds (5 minutes..30 days) |
| `max_uses` | `u32` *(new)*; `1` for `single_device`; 1..=1000 for `batch` (explicit at issue) |
| `host_binding` | optional hostname string 1..=255 *(new)*; single-device only; required when `replaces_node_id` is set; MUST be absent for `batch` |
| `replaces_node_id` | optional `NodeId` *(new)*; single-device only; requires `host_binding`; identifies the active old device; new request key MUST differ |
| `nonce` | fresh 32-byte random nonce (64 lowercase hex) |
| `signature` | Ed25519 signature, 128 lowercase hex |

Legacy token files (current schema without `schema_version`, `kind`,
`max_uses`, `issued_by`, `host_binding`, `replaces_node_id`) remain valid only
for the local `enrollment.token_file` path (section 11). They MUST NOT be
accepted in remote enrollment requests.

### 2.3 Signing format and domain separation

All new token, request and response signatures use the existing canonical JSON
encoding (strict canonical fields excluding signature) prefixed with a
domain-separation byte string:

- token: `b"nod-enrollment-token-v1\0" || canonical_json(token without signature)`
- request: `b"nod-enrollment-request-v1\0" || canonical_json(request without signature)`
- response: `b"nod-enrollment-response-v1\0" || canonical_json(response without signature)`

Ed25519 is the only signature algorithm. A signature made for one domain MUST
NOT verify for another. Legacy local tokens keep the existing signing bytes
(`canonical_json_without_fields(token, ["signature"])` without prefix); a legacy
token and a schema-version-1 token are distinguishable by `schema_version`.

### 2.4 Issuance and consumption rules

- Only a coordinator with `[coordinator.enrollment].enabled = true` issues
  tokens. The signing key is the coordinator node identity key and
  `coordinator_node_id` is its `NodeId`.
- Issuing requires a configured non-empty coordinator `trust.tenant` and
  `trust.trust_domain`; token fields use those bindings.
- Issuance commits the token metadata record durably (section 3) before the
  credential is returned. If the registry write fails, no credential is
  returned and the token does not exist.
- The credential (complete signed token document) is returned once to the
  issuing caller. The coordinator stores token metadata and consumption state,
  not a retrievable credential; a lost token cannot be recovered and is revoked
  or replaced by a new token.
- Revoking a token prevents all new redemptions and rejects all still-pending
  devices/uses created from that token; already-active devices stay active
  (device revocation/decommission is a separate lifecycle action).
- A token use is identified by `(token_id, node_id)`. The number of distinct
  node ids with a recorded use (pending, active, rejected or expired) counts
  against `max_uses`; rejecting/expiring a pending use does not refund it.
- Single-device normal token: first valid redemption creates an active device
  and response `status: active`. Batch tokens and re-enrollment tokens create a
  pending record and response `status: pending`.
- A token whose `max_uses` is reached rejects a different key with
  `enrollment.token_exhausted`. The same key retrying its recorded use is an
  idempotent retry (section 4.5), not a new use.

## 3. Coordinator enrollment registry

### 3.1 Authority, layout and durability

- The coordinator is the sole registry for remote enrollment tokens, uses and
  devices. Device-local records are a cache of the signed response and the
  local identity state; they are not authoritative for token consumption.
- Persisted state *(new)*: `<state>/private/enrollment-registry.json`, mode
  `0600`, in the existing `0700` private directory. Schema version is `1`.
- Mutations use an exclusive file lock `<state>/private/enrollment.lock` (mode
  `0600`) around load → validate → mutate → save, with a bounded wait
  (default 5 seconds; timeout is `enrollment.busy`, retryable, no state change).
  The lock MUST NOT be held across network I/O.
- Saves write a unique temporary file in the same private directory, fsync the
  file, atomic-rename over the registry, and fsync the directory before the
  result is returned. A crash before rename leaves the previous state intact;
  a crash after rename leaves the committed state.
- Missing file with enrollment enabled means an empty registry initialized with
  the coordinator node id, tenant and trust domain. A malformed file, unknown
  `schema_version`, or `coordinator_node_id`/binding mismatch fails closed with
  `enrollment.invalid_state`; it MUST NOT be overwritten or silently reset.
- The core exposes a registry store port so the coordinator worker and future
  hosted service can supply an equivalent transactional store. Any adapter MUST
  preserve the same atomicity, idempotency, ordering and schema semantics.
- The existing shared `CoordinatorSnapshot` schema version 1 is unchanged and
  remains observation-only. New enrollment status/list operations read the
  private registry store (or an equivalent service port); they do not widen
  the shared snapshot. Adding enrollment summary fields later requires schema
  version 2 with backward-compatible defaults.

### 3.2 Records

The version 1 registry document *(new)* contains:

- `schema_version: 1`, `coordinator_node_id`, `tenant`, `trust_domain`.
- `tokens: Map<token_id, EnrollmentTokenRecord>`:
  `token_id`, `kind`, `issued_by`, `issued_at`, `expires_at`, `max_uses`,
  `host_binding`, `replaces_node_id`, optional `revoked_at`, `revoked_by`,
  `revoke_reason`, and `uses: Map<NodeId, TokenUseRecord>`.
- `TokenUseRecord`: `node_id`, `hostname`, `labels`, `display_code`,
  `display_label`, `first_seen_at`, `pending_expires_at`, `state`
  (`pending | active | rejected | expired | replaced`), `updated_at`.
- `devices: Map<NodeId, EnrollmentDeviceRecord>`: `node_id`, `hostname`,
  `tenant`, `trust_domain`, `labels`, `display_code`, `display_label`,
  `first_seen_at`, `state` (`pending | active | rejected | expired | revoked`),
  `token_id`, optional `replaces_node_id`, `replaced_by`, `pending_expires_at`,
  `enrolled_at`, `accepted_at`, `accepted_by`, `rejected_at`, `rejected_by`,
  `reject_reason`, `expired_at`, `revoked_at`, `revocation_reason`, optional
  `profile` (operator-assigned existing profile/config reference).
- `hostnames: Map<hostname, NodeId>`: active hostname index only.
- `counters`: persisted transition counters *(new)*: `token_issued`,
  `token_revoked`, `uses_accepted`, `devices_rejected`, `devices_expired` and
  `devices_replaced`. Gauges are derived on read; request-path counters live
  in the daemon runtime snapshot (section 9). Per-node-id rate windows and the
  replay nonce guard are in-memory daemon state, not persisted registry
  records.

Token status is derived: `revoked` if `revoked_at` is set, `expired` if
`now >= expires_at`, else `active`.

### 3.3 State transitions

Device lifecycle:

1. unknown → `active`: first valid redemption of a normal single-device token.
2. unknown → `pending`: batch token redemption or re-enrollment token
   redemption. A re-enrollment pending record does not change the old active
   record or hostname index.
3. `pending` → `active`: operator `enrollment_device_accept`. For batch, the
   operator may assign a hostname and optional existing profile reference. For
   re-enrollment, the old active device atomically becomes `revoked`
   (`revoked_at`, reason `re_enrolled`, `replaced_by = new node id`), the
   hostname index points to the new node id, and the new device becomes active.
4. `pending` → `rejected`: operator `enrollment_device_reject` (optional
   reason). Token use remains consumed; for re-enrollment the old active device
   is untouched.
5. `pending` → `expired`: cleanup when `pending_expires_at <= now`. Token use
   remains consumed; old active device untouched.
6. `active` → `revoked`: accepted re-enrollment replacement. A revoked/replaced
   key can never become active again; a request from it fails
   `enrollment.key_revoked`, and handshake is refused.
7. `rejected`/`expired` are terminal for that use. The same key may enroll only
   with a newly issued token: the device record becomes a new pending/active
   record for the new token while the prior terminal use remains in the old
   token's use history and in audit. Revoked keys never re-enroll.

Token lifecycle:

- `active` → `revoked` by operator; all current `pending` uses/devices of that
  token become `rejected` (reason `token_revoked`) atomically; active devices
  remain active. Revocation is idempotent and permanent.
- Expiry is time-derived; expired tokens reject new uses and new pending
  devices, while an already-recorded pending/active use by the same key remains
  recoverable until the token record is pruned (section 4.4). Pending devices
  already redeemed before expiry stay acceptable until `pending_expires_at`
  unless the token is revoked.
- Cleanup prunes token records only when `now >= expires_at` and either no use
  remains pending or `now >= expires_at + 604,800` seconds (7-day retention
  grace, *(new)* fixed bound); it also prunes expired rate windows. Token
  records referenced by pending devices are always retained.

### 3.4 Pending retention, cleanup and list semantics

- `pending_ttl_secs` is coordinator configuration: default **86,400** seconds
  (24 hours), bounds **3,600..=2,592,000** seconds (1 hour..30 days).
- `pending_expires_at = first_seen_at + pending_ttl_secs`, fixed when the
  request is first accepted; retries NEVER extend it.
- `cleanup(now)` is deterministic and runs at the start of every registry read
  or mutation (`enrollment_status`, lists, issue, revoke, accept, reject, and
  enrollment request handling). Reads apply cleanup to an in-memory view
  without writing (ReadOnly/Pure). Every mutation applies cleanup first and
  persists the resulting document atomically. The daemon also runs a periodic
  cleanup task every 60 seconds that persists changes and records audit and
  `enrollment_expired` events exactly once. Cleanup marks expired pending
  device/use records `expired`, records `expired_at`, and prunes eligible
  token records; there are no persisted rate records to prune.
- Expired pending devices are rejected by cleanup: they disappear from the
  pending list, default accept/reject fails `enrollment.pending_expired`, and a
  late device request fails `enrollment.pending_expired`. Their token use
  remains consumed.
- An operator can accept or reject a pending device at any time before expiry;
  accept/reject earlier is not blocked by `pending_ttl_secs`.
- Listing:
  - `enrollment_devices` defaults to `state = pending`, sorted by
    `first_seen_at` then `node_id`; each entry shows `display_code`,
    `display_label`, `node_id`, hostname (claimed/bound/derived), `token_id`,
    `kind` or re-enrollment marker, `first_seen_at`, `pending_expires_at`, and
    labels. Optional filter `pending | active | rejected | expired | revoked |
    all` (default `pending`).
  - `enrollment_tokens` lists token metadata only (no credential, signature or
    nonce), filterable by `active | revoked | expired | all`.
  - Cleanup runs before each list; `state = expired` can still show terminal
    expired records for operator awareness.
- Capacity bounds: at most `max_pending_devices` pending devices (including
  pending re-enrollments); a new request needing a pending record beyond the
  cap fails `enrollment.pending_limit` with no use consumed and no state
  change. Retained token records are capped by `max_tokens`; issuing beyond the
  cap after cleanup fails `enrollment.registry_full`. Device records that carry
  active or revoked keys are retained so revoked keys never reactivate; they
  grow with the fleet and are included in backups.
- Backup: back up `enrollment-registry.json` together with the coordinator node
  identity key; keep the backup as security-sensitive state. Restore offline
  with the coordinator stopped, using an atomic file replace. Restoring an
  older backup can make tokens consumed after that backup redeemable again
  (until expiry/uses/revocation recorded in the restored state); operators MUST
  restore with that risk understood and revoke/replace unexpired tokens or wait
  for expiry. No automatic rollback generation is part of the first slice.

## 4. Wire protocol and limited enrollment session

### 4.1 Optional protocol feature

- New optional feature constant *(new)*: `remote-enrollment-v1`, negotiated as
  an optional feature in the existing signed `NodeHello`/`NodeHelloAck` feature
  intersection. Required features remain unchanged (`capabilities-v1`).
- Peers that implement it advertise `remote-enrollment-v1` in `NodeHello`
  features unconditionally; the ack echoes it when offered. Admission is
  config-dependent: active registry devices and existing trust anchors get a
  full session, while pending/rejected/expired/unknown keys get a limited
  session only when enrollment is enabled and the peer offered the feature.
  Old peers do not negotiate it and continue to work for non-enrollment
  messages.
- `EnrollmentRequest`/`EnrollmentResponse` message tags remain
  `enrollment_request`/`enrollment_response`; their payloads are schema version
  1 and carried as boxed `EnrollmentRequestV1`/`EnrollmentResponseV1` values
  *(new)*. The old `token_id`-only request is NOT accepted under the feature;
  legacy `EnrollmentRequest`/`EnrollmentResponse` remain only in the local
  `enrollment.token_file` path.
- An enrollment message on a session that did not negotiate
  `remote-enrollment-v1` is rejected with `capability.version_mismatch` before
  any state change. A device client refuses to send before messaging when the
  ack lacks the feature. There is no fallback to the old request shape.

### 4.2 Message schemas (schema version 1)

`EnrollmentRequest` *(new fields; replaces legacy wire payload)*:

| Field | Requirement |
|---|---|
| `schema_version` | `1` |
| `token` | complete signed token document (schema version 1) |
| `node_id` | requesting node `NodeId`; MUST equal session peer key and request signing key |
| `hostname` | 1..=255 non-empty; bound tokens require equality with `host_binding`; batch stores it as claimed hostname |
| `labels` | map of at most 256 string entries (existing label rules) |
| `display_code` | exactly 6 uppercase characters from alphabet `ABCDEFGHJKMNPQRSTUVWXYZ23456789` *(new)* |
| `display_label` | 1..=64 printable characters, no control characters *(new)*; device-supplied human label |
| `tenant`, `trust_domain` | MUST equal token bindings |
| `nonce` | fresh 32-byte random nonce per request attempt |
| `issued_at`, `expires_at` | RFC 3339 UTC; `expires_at > issued_at`; window at most 3,600 seconds (device uses 300 seconds) |
| `signature` | Ed25519 by `node_id` over the request domain bytes |

`EnrollmentResponse` *(new fields)*:

| Field | Requirement |
|---|---|
| `schema_version` | `1` |
| `token_id` | token that was redeemed |
| `node_id`, `coordinator_node_id` | enrolled node and signing coordinator |
| `tenant`, `trust_domain` | token bindings |
| `status` | `active` \| `pending` *(new)* |
| `hostname` | effective/assigned name (bound name, accepted hostname, or derived `node-<first 12 hex of node_id>` while pending) |
| `replaces_node_id` | optional echo for re-enrollment |
| `first_seen_at` | first request time, stable across retries |
| `enrolled_at` | optional; present when `status = active` |
| `pending_expires_at` | optional; present when `status = pending` |
| `issued_at`, `expires_at` | response validity window: `expires_at = issued_at + 3,600` seconds |
| `nonce` | request nonce echoed |
| `signature` | Ed25519 by coordinator over the response domain bytes |

Errors are returned as `OperationError` with `operation_id = "enrollment"`
(following the existing protocol error path) and the stable codes in
section 10; the session closes afterwards. Response/error messages contain no
token signature, nonce or credential material.

### 4.3 Limited session for unknown and pending devices

- The coordinator completes the normal signed handshake for a peer whose key is
  unknown, pending, rejected or expired only when enrollment is enabled, the
  peer negotiated `remote-enrollment-v1`, and its tenant/trust domain match the
  coordinator bindings. Revoked/replaced keys are refused at handshake with
  `enrollment.key_revoked`. Unknown peers without the feature keep the
  existing reject-before-session behaviour (auth failure, no state change).
  Admission is decided once during handshake verification via a read-only
  enrollment gate port over the coordinator registry: registry-active keys are
  admitted to a full session; pending/rejected/expired/unknown keys get a
  limited session when the feature was negotiated, enrollment is enabled and
  bindings match; revoked keys are refused with `enrollment.key_revoked`.
  Nothing is copied into `identity-state.json`. The enrollment handler runs in
  the daemon's `NodeProtocolServer`; `CoordinatorWorker::with_enrollment`
  exposes the same service to the harness and a future hosted service.
- A limited session permits **exactly one exchange**: one `EnrollmentRequest`
  followed by one `EnrollmentResponse` or `OperationError`; the server closes
  the stream immediately afterwards. No other message is permitted. A full
  session accepts an `EnrollmentRequest` only as an idempotent retry for an
  existing `(token_id, node_id)` use and closes the stream afterwards; a new
  token/request from an already-known active key is rejected
  `enrollment.duplicate_node` / `enrollment.request_mismatch` and never
  consumes a use.
- In a limited session ANY message other than that single `EnrollmentRequest`
  (for example `OperationRequest`, `Heartbeat`, `Presence`,
  `CapabilitiesUpdate`, `PolicyUpdate`, `TrustUpdate`, `KeyRotation`,
  `KeyRevocation`, `DesiredStateUpdate`, `LeaseRenew`, `LeaseRevoke`,
  `AuditForward`, `EventSubscribe`, `BuildLease`, `BuildClaim`, `BuildProgress`,
  `BuildCancel`, `BuildStepResult`, `GitOpsPermit`, store-path messages, or a
  second `EnrollmentRequest`) MUST be refused with
  `enrollment.session_limited`, the session closes, and no state is written.
  The limited session never exposes capabilities, events, policy/trust updates
  or audit forwarding.
- A known active device with an existing token use may send one
  `EnrollmentRequest` on a normal session as an idempotent retry only (for
  example after losing an immediate single-device response): the coordinator
  returns the existing active/pending response and closes that stream, or
  rejects a different token/request with `enrollment.duplicate_node` /
  `enrollment.request_mismatch`. It never changes identity or consumes a use.
- The device side dials only the configured pinned coordinator addresses,
  verifies the coordinator `NodeId`/pin through the handshake (not transport
  trust alone), requires the negotiated feature, sends exactly one request and
  accepts only one `EnrollmentResponse` or `OperationError` for that request
  before closing. It rejects mismatched coordinator, node id, token id, nonce,
  tenant/domain or status without persisting state.
- Pending polling uses the same one-exchange limited session: the device
  retries with the same token, key, hostname, labels, display code and label
  until it receives `active`, a terminal error, or `pending_expires_at`
  passes.

### 4.4 Order of checks

The coordinator validates every request under the registry lock in this order;
all checks happen before writing state:

1. **Size and field bounds:** canonical frame/envelope limits; token canonical
   JSON at most 16 KiB; request field bounds, request window <= 3,600 s,
   display code/label format, label count and string bounds. Violation:
   `enrollment.invalid_request` (or protocol malformed-frame handling).
2. **Rate limit:** per node id (`rate_limit_per_minute`); over limit:
   `enrollment.rate_limited` (retryable, hint with retry-after seconds), no
   state write. Every request that passes step 1 is counted. The rate window
   (at most 4096 node ids) and the nonce guard (8192 entries, kept until
   request expiry plus 60 seconds skew) are in-memory daemon state with no disk
   write. Pending-cap capacity is checked at the transition step before write.
3. **Token signature:** token schema version/structural fields; local
   coordinator id equals token `coordinator_node_id` (`enrollment.wrong_coordinator`);
   Ed25519 verification over the token domain (`enrollment.token_signature_invalid`).
4. **Expiry:** not-before with 60 seconds future clock skew tolerance
   (`enrollment.token_not_yet_valid`); `now < expires_at` required
   (`enrollment.token_expired`). Exception: an existing recorded use by the
   same session key may be recovered after token expiry while the token record
   is retained, unless the token is revoked in step 6; token expiry never
   admits a new use.
5. **Tenant and trust domain:** token bindings must equal the coordinator's
   configured `tenant`/`trust_domain` (`enrollment.wrong_tenant`,
   `enrollment.wrong_trust_domain`); later the request fields must equal the
   token bindings (`enrollment.request_mismatch`).
6. **Revocation and registry presence:** token record exists
   (`enrollment.token_unknown`), not revoked (`enrollment.token_revoked`);
   token-revoke cancellation of pending uses is applied here. A revoked token
   blocks even an existing-use retry.
7. **Remaining uses:** if `(token_id, session_node_id)` has an existing use,
   enter the idempotent retry path (no use increment). Otherwise
   `uses.len() >= max_uses` fails `enrollment.token_exhausted`.
8. **Request signature, session/key binding and target constraints:** request
   schema version, domain signature by `request.node_id`
   (`enrollment.request_signature_invalid`), `request.node_id == session peer
   key` (`enrollment.session_key_mismatch`), request time window with skew
   (`enrollment.request_expired`), token id and bindings match, bound hostname
   matches, labels/display fields valid, and on retry the immutable stored
   request fields (hostname, labels, display code, display label) match
   (`enrollment.request_mismatch`). The signature covers the complete token
   document. Before any write, validate naming/re-enrollment constraints
   using the verified request: active hostname conflict
   (`enrollment.hostname_conflict` or `enrollment.re_enrollment_required`),
   re-enrollment target missing/not active
   (`enrollment.re_enrollment_target`), binding/target mismatch
   (`enrollment.re_enrollment_mismatch`), duplicate/active node id
   (`enrollment.duplicate_node`), revoked key (`enrollment.key_revoked`),
   pending conflict (`enrollment.pending_conflict`), pending cap
   (`enrollment.pending_limit`).
9. **Nonce:** node id + request nonce must not be in the bounded in-memory
   replay guard (8192 entries, TTL request expiry + 60 seconds skew); duplicate
   is `enrollment.nonce_replay`. A nonce is recorded only after the durable
   commit succeeds or a successful idempotent read returns; earlier failed
   validation and storage failures do not consume a nonce.
10. **Atomic state transition:** apply the transition from section 3.3 under
    the lock, write/fsync/rename/fsync directory, commit nonce/rate/metrics,
    unlock, then send the response and close. No state is written before all
    checks pass.

### 4.5 Idempotent retry, lost responses, concurrency and crashes

- A retry after a lost response is a new request (fresh nonce, new session)
  signed by the same node key presenting the same token and the same stored
  display code/label/hostname/labels. The coordinator finds the existing
  `(token_id, node_id)` use and returns an equivalent response: same
  `status`, `node_id`, coordinator, bindings, hostname, `first_seen_at`,
  `enrolled_at`/`pending_expires_at`; the response is re-signed with the current
  request nonce and fresh response validity. No additional use is consumed and
  no device record is replaced. A different key presenting the same token is a
  new use (or `token_exhausted` when no uses remain).
- Crash before the durable rename: no consumption, no device record; the retry
  performs a normal first redemption.
- Crash after the durable rename but before/while sending the response: the
  state is consumed/active/pending; the retry recovers the equivalent response
  without consuming another use. The same applies to crash-during-accept/reject.
- Concurrent requests are serialized by the file lock (or equivalent
  transactional store). Exactly one key can consume a single-device use; at
  most `max_uses` distinct keys can consume a batch token; concurrent retries
  by one key consume one use; no lost update is allowed. Lock wait timeout is
  `enrollment.busy` (retryable, no write).
- Storage write failure is `enrollment.storage` (no state change; retryable).
- A response is never sent before the durable commit succeeds. Retries after
  the token record has been pruned fail `enrollment.token_unknown`; the device
  needs a newly issued token.

## 5. Device behaviour, display code and local state

- With `[enrollment].remote = true`, the device loads its token file once
  (regular file only: `symlink_metadata` then `O_NOFOLLOW` open, max 16 KiB;
  errors report only the category `io`, `json` or `schema`, never file
  contents or serde text), validates the token locally against the pinned
  coordinator key and configured tenant/trust domain/time window before
  connecting, and requires the configured node identity key.
- The device connects outbound using configured transport addresses/tickets.
  It sends one request per session as in section 4.3 and retries with
  exponential backoff between `retry_interval_secs` and `max_backoff_secs`.
  It never opens an inbound port and never accepts enrollment from a peer.
  A background worker performs the exchange without blocking daemon startup or
  its control socket and stops with the daemon.
- Display code *(new)*: generated locally with a CSPRNG as exactly 6 characters
  from `ABCDEFGHJKMNPQRSTUVWXYZ23456789` (unambiguous, uppercase; no
  `0/1/I/L/O`). The device generates a new code at most once per 10 seconds,
  persists it in `<state>/private/enrollment-pending.json` (schema version 1,
  mode `0600`) with `token_id`, `node_id`, `coordinator_node_id`,
  `display_code`, `display_label`, `hostname`, `labels`, `code_generated_at`,
  `local_first_attempt_at`, and after the first pending response the
  coordinator's `first_seen_at`/`pending_expires_at` and last error code; the
  whole flow (code, label, hostname, labels) is frozen for every retry of the
  same pending enrollment. A new code is generated only after the previous
  pending flow ends (active, rejected, expired or a different token id).
- Device label *(new)*: `[enrollment].display_label` if set, otherwise the OS
  hostname; 1..=64 printable characters. It is shown with the code; it is not
  identity. The same device label may be used by multiple batch devices; code,
  node id prefix, first-seen time and the operator list disambiguate them.
- Device local state, status and display without a screen *(new, DEC-6)*:
  provisioning/Entrance A uses a host-bound single-device token in
  `enrollment.token_file` and activates immediately; image devices always use
  a batch token delivered as the seed file `/nod-seed/enrollment.token` on the
  installer medium (schema v1, `kind = batch`, `coordinator_node_id` equal to
  the image's enrollment pin, not expired; otherwise the installer refuses
  `seed-invalid`). The installer copies a valid seed to
  `/mnt/var/lib/nod/private/enrollment.token` (mode `0600`, owner `nod`) after
  the guard-path check and before the installed marker rename; the medium
  keeps its seed for further devices. qcow2 seeding is not supported. On every
  local enrollment state change the device writes the line
  `nod-enroll: state=<state> code=<code|-> label="<label>" node=<first 12 hex>
  expires=<rfc3339|->` to `/dev/console` (ttyS0 and tty1), the journal and the
  non-secret status file `<state>/enrollment-status.json` (mode `0644`,
  schema version 1: `state`, `code`, `label`, `node_id`,
  `coordinator_node_id`, `pending_expires_at`, `last_error_code`; never the
  token), and emits an `enrollment_local_state` event. LED/QR/local page/audio
  and printed labels are out of core and read this status file; no core
  pairing UI exists. A screenless device is recognised by accepting it by
  `node_id` (never by code): leaving a screenless device booted and enumerated
  without operator output onboards one device at a time, and exactly one new
  pending entry appears with `first_seen_at` at boot. The display code is
  always a human label, never authorization.
- On `pending` response the device verifies the response and records
  `pending_expires_at`, emits a local pending event/log/status line containing
  the display code and label, and retries until active or a terminal error.
  Pending polling waits `min(retry_interval_secs * 2^n, 30)` seconds after each
  pending response (`PENDING_POLL_CAP_SECS = 30`) so operator acceptance is
  observed within 30 seconds. Retryable errors — `enrollment.busy`,
  `enrollment.rate_limited` (honouring a retry-after hint),
  `enrollment.pending_limit`, `enrollment.storage`, transport/handshake
  failures and `enrollment.token_not_yet_valid` (clock skew) — back off up to
  `max_backoff_secs` with ±10% jitter. Terminal errors —
  `enrollment.pending_rejected`, `enrollment.pending_expired`,
  `enrollment.token_expired`, `enrollment.token_revoked`,
  `enrollment.token_unknown`, `enrollment.token_exhausted`,
  `enrollment.key_revoked`, `enrollment.wrong_*`, `enrollment.invalid_token`,
  `enrollment.request_mismatch`, `enrollment.re_enrollment_*`,
  `enrollment.hostname_conflict`, `enrollment.duplicate_node`,
  `enrollment.pending_conflict`, `enrollment.session_limited` and
  `capability.version_mismatch` — clear the pending file, set status
  `failed:<code>` and idle until reload or token file inode/mtime change.
- On `active` response the device verifies signature, coordinator pin,
  node/token ids, nonce, tenant/domain, hostname and status, then atomically
  records its own active enrollment identity in the existing private
  `identity-state.json` (enrollment record and own hostname key state, matching
  the local path's active record; it checks its own node entry status rather
  than hostname, adds an `EnrolledNode` and registers the active hostname key
  like the local path, does not modify `used_tokens`, and adds no new identity
  state fields) and clears the pending file. It does NOT add trust anchors,
  authorization keys, peers, policy grants or deployment authority; those stay
  from the image/deployed configuration (ADR-064/ADR-091).
- The device never logs, emits in events or persists the token credential
  outside the configured token file. Errors and logs never contain the token
  document, signature or nonce.

## 6. Naming, re-enrollment and operator acceptance

- A bound token (`host_binding`) determines the hostname: a request with a
  different hostname fails `enrollment.request_mismatch`.
- An unbound single-device token accepts the request hostname if it is not an
  active hostname. A bound or claimed hostname that targets an active device
  without a matching `replaces_node_id` fails
  `enrollment.re_enrollment_required`; other name collisions (for example an
  operator accepting a batch device with an active hostname) fail
  `enrollment.hostname_conflict`.
- A batch device gets the derived name `node-<first 12 lowercase hex of node
  id>` while pending (and after acceptance if the operator assigns no
  hostname). The claimed request hostname is stored as metadata and cannot take
  over an active name. Operator acceptance may assign a hostname
  (`--hostname`) and an optional existing configuration/profile reference
  (`--profile`); a taken active hostname fails `enrollment.hostname_conflict`.
  `profile` is an informational reference to an existing configuration/profile
  and does not create or resolve configuration in this slice.
- An active name is never silently taken over. Re-enrollment/reimaging uses a
  new single-device token with `host_binding = old hostname` and
  `replaces_node_id = old active node id`, issued only when that old record is
  active and matches tenant/domain (`enrollment.re_enrollment_target`
  otherwise). The request key MUST differ from the old key.
- Re-enrollment redemption creates a pending replacement; the old key remains
  active and usable and the hostname index is unchanged. The response is
  `pending` with `replaces_node_id`. A second different pending replacement for
  the same target fails `enrollment.pending_conflict`.
- On operator acceptance of a re-enrollment: atomically mark the old device
  `revoked` (`revoked_at`, reason `re_enrolled`, `replaced_by`), mark the new
  device `active`, update the hostname index, mark token use `active`, and audit
  `identity`. Old-key handshakes then fail `enrollment.key_revoked`. The new
  device polling receives `active` and persists its local active state.
- Rejecting or expiry of a re-enrollment leaves the old key active; the old
  device is not modified. If the old key is revoked/decommissioned (or its
  hostname binding changes) before acceptance, or this is observed on retry,
  the pending replacement is atomically marked `rejected` with reason
  `old_key_not_active`, the old record is unchanged, the caller gets
  `enrollment.re_enrollment_target`, and the device's next attempt gets
  `enrollment.pending_rejected`; the operator issues a new token once the
  hostname is free.
- Negative cases: revoked or replaced key cannot re-enroll (`key_revoked`);
  reusing the old key as the new key fails (`re_enrollment_mismatch`); a normal
  bound token cannot replace an active hostname (`re_enrollment_required`); a
  new key already active elsewhere fails `enrollment.duplicate_node`; a token
  whose old host/node changed before acceptance is rejected as above;
  re-enrollment pending replacement never takes over before acceptance.
- Re-enrollment targets are resolved from the coordinator enrollment registry
  only: only devices active in that registry can be replaced; locally-enrolled
  or static flake hosts are rejected with `enrollment.re_enrollment_target`.
  Hostname conflicts are checked against the registry only, not against flake
  hosts (configuration/profile resolution is CFG-3/M3.1; the M2.3 profile
  module provides only the host-side `nod.deviceProfile` contract).
- Key rotation (`RotationStatement`) remains the existing dual-signed same-key
  lifecycle path; re-enrollment is the explicit replacement path when a new key
  must be accepted by an operator. Local `reenroll_replace` semantics for
  self-hosted local tokens are unchanged.
- Enrollment (including acceptance) never grants deployment authority. After
  acceptance the coordinator knows the device, but rollout permits, policy,
  approval, authority and trust rules still apply; the operator assigns an
  existing NixOS configuration/profile reference, and no configuration is
  generated automatically. The M2.3 `nod.deviceProfile` module (ADR-097)
  supplies the host-side container profile; automatic configuration/profile
  resolution and generation are CFG-3/M3.1.

## 7. Configuration and NixOS module options

### 7.1 Device `[enrollment]`

Existing options keep their current meaning and validation: `token_file`
(path to a token file, never inline; existing non-empty path validation;
recommended absolute; token read out of band), `coordinator_node_id` (64-hex),
`coordinator_addresses` (non-empty tokens), `trust_anchor` (64-hex coordinator
pin). New options *(new)*:

| Key | Type | Default | Bounds / validation |
|---|---|---|---|
| `remote` | bool | `false` | `true` enables remote coordinator enrollment; requires `token_file`, pinned coordinator, non-empty `coordinator_addresses`, node identity and an enabled outbound transport able to dial the coordinator |
| `display_label` | optional string | unset (OS hostname) | 1..=64 printable chars, no control chars |
| `retry_interval_secs` | u64 | `5` | 1..=300 |
| `max_backoff_secs` | u64 | `300` | `>= retry_interval_secs`, `<= 3600` |

Validation and behaviour:

- Pinned coordinator id is `coordinator_node_id` if set, otherwise
  `trust_anchor`; if both are set and differ, configuration fails. Remote mode
  requires the pin, at least one address, configured node identity, an enabled
  Iroh transport and configured tenant/trust-domain bindings.
- `remote = false` (default) keeps the existing local token-file enrollment
  path and legacy token schema unchanged. A schema-version-1 remote token in
  `token_file` with `remote = false` is a configuration error directing the
  operator to enable remote enrollment.
- `remote = true` requires a schema-version-1 token; a legacy token is rejected
  with `enrollment.invalid_token`/configuration error. The token file is never
  rendered inline in `/etc/nod/node.toml` or the Nix store; the token loader
  enforces a regular file, symlink rejection, the 16 KiB limit and category-only
  errors.
- Local pending state lives at `<state>/private/enrollment-pending.json`
  (mode `0600`, schema version 1); it contains no token credential. The local
  first attempt time is stored until a pending response replaces it with the
  coordinator's `first_seen_at`/`pending_expires_at`.
- NixOS module options *(new)*: `nod.node.enrollment.remote` (bool, default
  false), `nod.node.enrollment.displayLabel` (nullOr str, default null),
  `nod.node.enrollment.retryIntervalSecs` (int, default 5),
  `nod.node.enrollment.maxBackoffSecs` (int, default 300). They render to
  `node.toml` keys `remote`, `display_label`, `retry_interval_secs` and
  `max_backoff_secs`; module assertions enforce the bounds above and the
  remote-mode requirements.

### 7.2 Coordinator `[coordinator.enrollment]`

New subtable under the existing coordinator role configuration *(new)*; the
coordinator signing key is the node identity key and `coordinator.node_id`
must equal it; `trust.tenant` and `trust.trust_domain` must be non-empty. A
node is an enrollment coordinator only when `[coordinator] enabled = true`,
`coordinator.node_id` equals its own identity key and
`[coordinator.enrollment] enabled = true`. When `identity.node_id` is pinned,
equality is checked at configuration time; otherwise it is checked at daemon
start after the node key is loaded (the CLI coordinator surface checks the same
invariant). A mismatch is `NodError::config`. The coordinator enrollment and
CLI operator path runs as root or the `nod` service user; the private state
directory is `0700` and registry files are `0600`.

| Key | Type | Default | Bounds / validation |
|---|---|---|---|
| `enabled` | bool | `false` | requires `coordinator.enabled = true`, matching coordinator node id, non-empty tenant/trust domain |
| `pending_ttl_secs` | u64 | `86400` | 3600..=2,592,000 (1 hour..30 days) |
| `max_pending_devices` | u32 | `1024` | 1..=10,000 |
| `max_tokens` | u32 | `4096` | 1..=65,536 |
| `rate_limit_per_minute` | u32 | `10` | 1..=600 |

Fixed protocol limits: token lifetime 300..=2,592,000 seconds (CLI default
86,400); batch `max_uses` required 1..=1000; single-device `max_uses` = 1;
request window <= 3,600 seconds (device uses 300); token JSON <= 16 KiB;
display code 6 chars; token record retention grace after expiry 604,800
seconds; clock-skew tolerance 60 seconds; replay guard at least 8192 entries.

`CoordinatorWorkerConfig` *(new field)* carries the same enrollment settings
(`enrollment: Option<CoordinatorEnrollmentConfig>`) with identical defaults and
bounds; the worker/library takes the registry store port. NixOS module options
*(new)*: `nod.node.coordinator.enrollment.enabled` (bool, default false),
`nod.node.coordinator.enrollment.pendingTtlSecs` (int, default 86400),
`nod.node.coordinator.enrollment.maxPendingDevices` (int, default 1024),
`nod.node.coordinator.enrollment.maxTokens` (int, default 4096),
`nod.node.coordinator.enrollment.rateLimitPerMinute` (int, default 10),
rendered under `[coordinator.enrollment]` when coordinator is configured.

## 8. CLI, catalog, MCP and schemas

All operations are defined once in the catalog (`groups: Coordinator`, `scope:
none`, `open_world: false`, `long_running: false`, `streaming_events: false`,
required node capability `coordinate.plan`). Mutating operations are
policy-authorized and audit-logged; read-only operations are pure.

| Catalog operation *(new)* | CLI | Effect / idempotency | MCP-exposed | Notes |
|---|---|---|---|---|
| `enrollment_status` | `nod coordinator enrollment status [--state-dir]` | read_only / pure | yes | Enabled flag, coordinator bindings, pending/active/terminal counts, token counts, configured limits, metrics; no credentials |
| `enrollment_tokens` | `nod coordinator enrollment token list [--state active\|revoked\|expired\|all]` | read_only / pure | yes | Token metadata only (id, kind, issued_by, times, max/used, host binding, replaces, status, revocation info); never token/signature/nonce |
| `enrollment_token_issue` | `nod coordinator enrollment token issue --kind single-device\|batch [--host HOST] [--replace-node-id ID] [--max-uses N] [--ttl-secs S] [--token-out PATH]` | state_changing / non_idempotent | **no** (returns credential) | Returns credential once in the direct response; `--max-uses` is required for batch (1..=1000) and fixed to 1 for single-device; `--replace-node-id` requires `--host` and single-device; validates re-enrollment target; `--token-out` writes atomically mode `0600` and refuses symlinks or an existing path |
| `enrollment_token_revoke` | `nod coordinator enrollment token revoke TOKEN_ID [--reason TEXT]` | destructive / idempotent | yes | Cancels pending uses; active devices unaffected; repeated revoke returns summary |
| `enrollment_devices` | `nod coordinator enrollment device list [--state pending\|active\|rejected\|expired\|revoked\|all]` | read_only / pure | yes | Default pending; shows display_code, display_label, node_id, hostname, first_seen_at, pending_expires_at; cleanup applied first |
| `enrollment_device_accept` | `nod coordinator enrollment device accept NODE_ID [--hostname NAME] [--profile REF]` | state_changing / idempotent | yes | Pending only; assigns existing hostname/profile reference (no config generation); re-enrollment atomically revokes old key |
| `enrollment_device_reject` | `nod coordinator enrollment device reject NODE_ID [--reason TEXT]` | state_changing / idempotent | yes | Pending only; leaves old key active for re-enrollment |

Notes:

- `max_uses` for `batch` is required explicitly in 1..=1000; single-device
  accepts only `1`/default. `--ttl-secs` default 86400, bounds 300..=2592000.
  CLI value `single-device` maps to token kind `single_device`.
- Policy/approval: read-only ops use `ApprovalTargetPolicy::unsupported()`;
  mutating enrollment ops use `ApprovalTargetPolicy::open()` (no plan hash;
  policy may require an approval assertion and approver distinction). Operations
  call `ctx.authorize(capability_id, &[], now())` like existing catalog ops.
- MCP exposure decision: list/status (read-only pure) and revoke/accept/reject
  (state-changing, policy-gated, audited) are MCP-exposed. Issuing is never
  exposed over MCP because it returns a credential. A deployment that wants
  human-only acceptance/revocation denies those capabilities in policy.
- Accept/reject idempotency: accept on an already-active device returns the
  active record with no state change (retry after a lost operator response),
  and reject on an already-rejected device returns the rejected record;
  accept/reject on terminal expired/revoked devices fails typed
  (`enrollment.not_pending`/`enrollment.pending_expired`/
  `enrollment.key_revoked`), and reject on an active device fails
  `enrollment.not_pending`. Accept `hostname` is 1..=255 non-empty and must
  equal the token binding for re-enrollment; `profile` is 1..=128 printable
  characters (opaque reference, no config generation); reject/revoke `reason`
  text is at most 256 printable characters.
- CLI commands on the coordinator host use the coordinator node identity key
  (from node configuration/`[identity]`, default `<state>/private/node.key`)
  and private state directory; `--state-dir` and node-config resolution follow
  existing commands. When enrollment is disabled they fail
  `enrollment.disabled`. The core exposes typed operations through the worker
  library for the future hosted service.
- Credential non-exposure: the complete token document is returned only in the
  `enrollment_token_issue` result (`data.token`), printed once in human CLI mode
  with a "store this token now; it will not be shown again" warning, or written
  once by `--token-out`. `--token-out` is exclusive with printing the credential:
  the file is created exclusively (`create_new`, mode `0600`, `O_NOFOLLOW`,
  fsynced and directory-synced), refuses symlinks or an existing path, and the
  result carries `data.token = null` and `data.token_out = <path>` while the
  human path prints only the path. Envelope/error sanitising must never strip
  the issue result's `data.token` (it is the one allowed credential return),
  while MCP/daemon logs never record it. It MUST NOT appear in logs, stderr,
  audit entries, events, metrics, error messages/hints/details, token/device
  status or list outputs. Audit/events carry `token_id` only.
  `enrollment_tokens` never returns signature or nonce. The client reads
  `OperationError.error.code` directly; protocol-to-domain error mapping
  preserves `enrollment.*` codes. Device-side terminal/retryable classification
  follows section 5 (A9).
- Schemas committed under `docs/reference/schemas/`: new
  `enrollment_*.input.json`/`output.json` for every operation, new protocol
  `enrollment_token.schema.json`, updated
  `protocol/enrollment_request.schema.json` and
  `protocol/enrollment_response.schema.json` plus envelope/message snapshots,
  and updated `node-config.schema.json`. Regenerate with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`; update catalog/MCP
  count tests and module metadata fixtures with the implementation.

## 9. Policy, audit, events and metrics

- **Policy:** operator catalog operations are authorized by the local policy
  for their capability id (`enrollment_status`, `enrollment_tokens`,
  `enrollment_token_issue`, `enrollment_token_revoke`, `enrollment_devices`,
  `enrollment_device_accept`, `enrollment_device_reject`); policy may deny,
  require approval, or narrow in the usual way. The device enrollment exchange
  is not a catalog capability and is authorized only by the token, configured
  feature, limits and registry rules. Enrollment adds no trust anchor, peer
  grant, policy rule or authority; accepted devices remain subject to existing
  default-deny remote policy and ADR-068/ADR-091 rules.
- **Audit:** use the existing `identity` audit operation
  (`AuditOperation::identity()`, signed v5 entries) for token issue/revoke and
  device pending/active/accepted/rejected/expired/replaced transitions; actor
  and actor chain identify the operator (CLI local actor or service principal);
  details include `token_id`, `kind`, `node_id`, `hostname`, `display_code`,
  `display_label`, transition/outcome, reason and correlation id; NEVER include
  the token document, signature, nonce or credential bytes. Audit entries are
  stored/forwarded through the existing signed audit chain/forwarder; the
  coordinator worker/library records through the audit port, and the hosted
  service persists equivalent records.
- **Events:** new daemon/coordinator event variants *(new)* with payloads
  containing no token material (device local changes also emit
  `enrollment_local_state` with state, code, label, node ids, hostname,
  timestamps and last error code):

  | Event | Payload (secret-free) |
  |---|---|
  | `enrollment_token_issued` | `token_id`, `kind`, `host_binding`, `replaces_node_id`, `max_uses`, `expires_at`, `issued_by` |
  | `enrollment_token_revoked` | `token_id`, `revoked_by`, optional `reason` |
  | `enrollment_pending` | `node_id`, `hostname`, `token_id`, `display_code`, `display_label`, `first_seen_at`, `pending_expires_at` |
  | `enrollment_active` | `node_id`, `hostname`, `token_id`, `first_seen_at`, `enrolled_at`, optional `replaces_node_id` |
  | `enrollment_rejected` | `node_id`, `token_id`, optional `reason` |
  | `enrollment_expired` | `node_id`, `token_id`, `expired_at` |
  | `enrollment_replaced` | `old_node_id`, `new_node_id`, `hostname`, `token_id` |

- **Metrics:** `EnrollmentMetrics` *(new)* in the coordinator enrollment status
  snapshot (and Prometheus-equivalent counters in the hosted service): counters
  `token_issued_total`, `token_revoked_total`, `requests_total`,
  `requests_accepted_total`, `requests_rejected_total`,
  `idempotent_retries_total`, `rate_limited_total`, `devices_rejected_total`,
  `devices_expired_total`, `devices_replaced_total`,
  `registry_lock_timeouts_total`; gauges `devices_pending`, `devices_active`,
  `tokens_active`. Persisted transition counters live in registry `counters`
  (`token_issued`, `token_revoked`, `uses_accepted`, `devices_rejected`,
  `devices_expired`, `devices_replaced`), gauges are derived on read, and
  request-path counters (`requests_total`, `requests_rejected_total`,
  `idempotent_retries_total`, `rate_limited_total`,
  `registry_lock_timeouts_total`) are exposed in daemon
  `RuntimeSnapshot.metrics` (`daemon_metrics` schema changes). No token ids,
  node ids or display codes as metric labels.
- **Events from CLI operator operations:** CLI-run operator operations emit
  events only when the process has an event sink (daemon/hosted service). The
  signed audit log is authoritative and reaches the daemon through
  `DaemonAuditStore`; device-request transitions and periodic cleanup always
  emit audit and events inside the daemon. Device local state changes emit
  `enrollment_local_state` (secret-free payload: state, token_id, node_id,
  coordinator id, hostname, display code/label, timestamps and last error
  code).
- **Display code is not authorization:** no policy or exchange check branches
  on `display_code` except format; matching a displayed code never makes a
  request valid, and `enrollment_device_accept` takes `node_id`, not the code.

## 10. Stable error codes

New typed error type `EnrollmentError` (or equivalent `NodError::Enrollment`)
maps to stable codes. Wire errors use `ProtocolErrorBody` and close the
session; catalog errors use the machine-interface envelope and exit codes by
API kind. No error message, hint or detail may contain token/signature/nonce
values; existing sanitization removes secret-like keys.

| Code | When | Protocol kind | API kind | Retryable |
|---|---|---|---|---|
| `capability.version_mismatch` | feature not negotiated; old peer | capability | capability | false |
| `enrollment.disabled` | coordinator enrollment not enabled/configured | unavailable | unavailable | false |
| `enrollment.invalid_request` | malformed/oversized request, bad fields/display code/label | auth | invalid_input | false |
| `enrollment.invalid_token` | token schema version/fields invalid | auth | auth | false |
| `enrollment.token_signature_invalid` | token signature invalid | auth | auth | false |
| `enrollment.wrong_coordinator` | token coordinator id != local coordinator | auth | auth | false |
| `enrollment.token_not_yet_valid` | token not-before beyond skew | auth | auth | false |
| `enrollment.token_expired` | token expired (no recorded recoverable use) | auth | auth | false |
| `enrollment.wrong_tenant` | tenant mismatch | auth | auth | false |
| `enrollment.wrong_trust_domain` | trust-domain mismatch | auth | auth | false |
| `enrollment.token_revoked` | token revoked or pending cancelled by revoke | auth | auth | false |
| `enrollment.token_unknown` | valid token id absent from registry | auth | auth | false |
| `enrollment.token_exhausted` | max uses consumed by other keys | auth | auth | false |
| `enrollment.request_signature_invalid` | request signature invalid | auth | auth | false |
| `enrollment.request_expired` | request outside time window | auth | auth | false |
| `enrollment.request_mismatch` | request/token/stored-retry fields mismatch | auth | invalid_input | false |
| `enrollment.session_key_mismatch` | request node id != session peer key | auth | auth | false |
| `enrollment.session_limited` | message other than one enrollment request in limited session | auth | refused | false |
| `enrollment.nonce_replay` | request nonce replay | auth | refused | false |
| `enrollment.rate_limited` | per-node-id rate limit exceeded | unavailable | rate_limited | true |
| `enrollment.pending_limit` | pending device cap reached | unavailable | busy | true |
| `enrollment.registry_full` | retained token cap reached at issue | unavailable | unavailable | false |
| `enrollment.busy` | registry lock wait timeout | conflict | busy | true |
| `enrollment.storage` | registry write failure (no state change) | internal | internal | true |
| `enrollment.hostname_conflict` | active hostname taken / duplicate name | conflict | conflict | false |
| `enrollment.duplicate_node` | node id already active/known | conflict | conflict | false |
| `enrollment.re_enrollment_required` | active hostname targeted without re-enrollment binding | conflict | refused | false |
| `enrollment.re_enrollment_target` | old target missing/not active/changed | conflict | conflict | false |
| `enrollment.re_enrollment_mismatch` | replaces binding/node mismatch or same key | auth | invalid_input | false |
| `enrollment.key_revoked` | revoked/replaced key cannot enroll | auth | auth | false |
| `enrollment.pending_conflict` | conflicting pending replacement/request | conflict | conflict | false |
| `enrollment.pending_rejected` | retry after operator rejection | auth | refused | false |
| `enrollment.pending_expired` | pending expired by TTL/cleanup | auth | refused | false |
| `enrollment.not_found` | operator token/device not found | n/a | not_found | false |
| `enrollment.not_pending` | accept/reject on non-pending device | n/a | conflict | false |
| `enrollment.invalid_state` | registry corrupt/unsupported version/coordinator mismatch | internal | config | false |

Existing input validation errors may use the existing `invalid_input` code.
Protocol mapping must map `enrollment.*` codes to the table's kinds (extending
the existing code-prefix mapping); API kinds map to existing exit codes and CLI
envelopes. Device-side errors use the same codes where they surface in device
status/config errors.

## 11. Migration and compatibility

- Existing local `enrollment.token_file` path keeps working unchanged with
  legacy token files (`schema_version` absent): same token verification bytes,
  same local `IdentityService`/`EnrollmentRegistry` active/re-enroll behaviour,
  no coordinator contact, no config change. `[enrollment].remote` defaults
  false.
- Self-hosted setups are unchanged unless `[coordinator.enrollment].enabled`
  is set on a coordinator: no new required files, options or feature
  requirements; existing `CoordinatorSnapshot` v1 remains compatible.
- New remote tokens are schema version 1 with domain-separated signatures and
  are accepted only over `remote-enrollment-v1` with `remote = true`; legacy
  tokens are rejected remotely. Old peers do not negotiate the feature and are
  refused before side effects; no protocol version bump is needed because it is
  an optional feature.
- New coordinator state is private `<state>/private/enrollment-registry.json`
  schema version 1; absent file initializes empty when enabled; unknown/newer
  schema versions fail closed. There is no migration from device-local used
  token sets or legacy token files to the coordinator registry; devices that
  previously enrolled locally can be enrolled with new remote tokens.
- Existing local device token use and coordinator snapshot are independent of
  the new registry. Backups must include the registry with the coordinator
  identity key (section 3.4).
- Implementation follow-ups: update `docs/reference/configuration.md`,
  NixOS module metadata fixtures, `docs/reference/schemas/` snapshots (catalog,
  protocol, node-config), catalog/MCP count assertions (now 67 catalog
  operations / 65 MCP tools on the default surface; 69 / 67 with the
  experimental config-layer feature), agent guide/help text and verification
  matrix when code lands. The new schema snapshots include
  `protocol/enrollment_token.schema.json` and updated request/response/message/
  envelope, `node-config`, and `daemon_metrics`/`daemon_status` snapshots.
- Wire compatibility (A18): tags `enrollment_request`/`enrollment_response`
  stay unchanged; payloads become boxed `EnrollmentRequestV1`/
  `EnrollmentResponseV1` under `remote-enrollment-v1`. The old payloads are
  not accepted remotely and are retained only for the local domain path.

## 12. Proof and verification plan

### Unit and integration tests (required before claiming M2.2 complete)

1. **Token and signing:** field bounds, schema version, `max_uses` rules,
   domain separation (token/request/response signatures do not cross-verify),
   coordinator pin/wrong key, tenant/domain, expiry/not-before skew, legacy
   local token verification unchanged, remote token rejected without
   `remote = true`.
2. **Registry durability:** atomic temp+fsync+rename, private `0600` file and
   `0700` dir, schema version/coordinator mismatch fails closed, lock
   serialization, lock timeout, cleanup marks expired pending and prunes only
   eligible token records, backups/restore documented behavior.
3. **Redemption negative matrix:** replay (request nonce reuse; same token by a
   second key on single-device), concurrent redemption (single-device one
   active and one exhausted; batch `max_uses` N with >N distinct keys yields
   exactly N uses; concurrent same-key retry one use), token expiry, request
   expiry, token revocation (new redemption rejected, pending cancelled, active
   devices unaffected, retry after revoke rejected), wrong tenant, wrong trust
   domain, wrong coordinator/pin (token signed by another coordinator; device
   pin mismatch; response wrong coordinator), exhausted uses, wrong session key,
   bad request signature, request-field/token mismatch, pending cap and token
   cap.
4. **Crash and lost-response:** injectable failpoints before durable rename (no
   state; retry succeeds once) and after rename/before response (state consumed;
   retry same key/token returns equivalent response, use count unchanged, fresh
   response nonce; different key counts new use); crash during accept/reject;
   storage error no state change.
5. **Unknown/pending session restriction:** unknown key with feature negotiated
   may send one `EnrollmentRequest`; every other message type (OperationRequest,
   Heartbeat, Presence, CapabilitiesUpdate, PolicyUpdate, TrustUpdate,
   KeyRotation, KeyRevocation, DesiredStateUpdate, LeaseRenew/Revoke,
   AuditForward, EventSubscribe, BuildLease/Claim/Progress/Cancel/StepResult,
   GitOpsPermit, store-path messages, second `EnrollmentRequest`) yields
   `enrollment.session_limited`, closes, leaves registry unchanged; unknown
   key without feature is refused; enabled feature but disabled enrollment
   refuses; pending key gets the same single-exchange restriction; revoked key
   handshake refused.
6. **Display code and pending UX:** code alphabet/length, generation/reuse
   across retries and restart, generation rate limit, label validation, first
   seen/label persisted, display-code collision allowed, matching display code
   with wrong token/key/host still rejected and never authorizes, cleanup/
   list default pending, accept/reject before expiry, expiry cleanup errors,
   accept/reject idempotency and non-pending conflicts, hostname assignment and
   derived batch name.
7. **Re-enrollment:** issuance requires active old node/host binding; pending
   replacement leaves old key active; operator accept atomically revokes old
   and activates new and updates hostname index; reject/expire leaves old
   active; old key handshake rejected after accept; revoked/replaced key cannot
   re-enroll; normal token cannot overwrite active host; wrong old host/node,
   same old/new key, new key active elsewhere, stale target before accept, and
   conflicting pending replacement all fail typed.
8. **Operator surface, policy, audit, metrics, credential exposure:** issue/
   list/revoke/accept/reject/status through catalog operations; MCP tool list
   excludes `enrollment_token_issue`; policy denial and required approval for
   mutating ops; audit entries for every transition; events and metrics payloads;
   capture logs/stdout/stderr/audit/events/metrics/errors and assert no token
   document, signature or nonce appears (envelope sanitising keeps the issue
   result's `data.token` and never strips it; MCP/daemon logs never record it);
   issue credential returned once; list/status metadata only; `--token-out`
   mode `0600`, fsync, `O_NOFOLLOW`, symlink/overwrite refusal and
   `data.token = null` / `data.token_out = path`.
9. **Compatibility:** legacy local token-file enrollment still passes its
   existing tests; self-hosted config without enrollment options behaves
   identically; schema snapshots check fails if new/changed DTOs are not
   regenerated.

### VM plan

- New NixOS VM test `tests/nixos/vm-enrollment.nix` *(new; test infrastructure
  only)*: coordinator VM with nod daemon/coordinator enrollment enabled and its
  node key (fixed/pinned key file), a local self-hosted Iroh relay with TLS
  (same fixture pattern as `tests/nixos/vm-fleet.nix`), and a device VM with
  outbound-only loopback-bound Iroh configured to the relay (direct paths
  blocked/unavailable), firewall with no open ports, no inbound listener,
  `[enrollment].remote = true`, token file, pinned coordinator node
  id/address and node identity. Phase 0 covers the legacy local
  `enrollment.token_file` path (no prior VM covered it). P1 single-device token
  activates immediately and writes registry/identity state with no token in the
  journal; P2 wipe key/identity then batch token pending, console/journal code
  equals device list code, operator accept activates within 30 s; P3 single
  token replay with a new key fails `token_exhausted`; P4 harness
  `enrollment-probe --message heartbeat` yields `session_limited` with registry
  bytes unchanged; P5 re-enrollment requires acceptance and revokes the old key
  (old handshake refused); P6 enrollment alone grants no authority (capability
  call refused by default-deny policy). Budget: under 10 minutes KVM, 1 GiB per
  VM; also re-run `vm-fleet` and `vm-daemon`.
- Flow: issue a single-device or batch token via CLI on the coordinator;
  boot/start the device; assert it sends enrollment over the relay, prints/
  emits display code + label, and appears in `nod coordinator enrollment device
  list` with matching code/label/node id/first-seen; for batch, assert pending
  until `nod coordinator enrollment device accept` then device becomes active
  after retry; assert coordinator lists the active device and device local
  identity state; assert no inbound port was opened on the device and token
  material never appears in daemon logs; assert deployment is still refused
  without policy/permit/authority (enrollment alone grants nothing).
- Negative VM checks: replaying the token from a second key/device fails;
  sending a non-enrollment message from an unknown device is refused and closes;
  stopping/replaying after lost response does not create a second device;
  re-enrollment with a token bound to the old host requires operator acceptance
  and revokes the old key; existing self-hosted local token-file VM path keeps
  working. Record exact commands and results in the verification matrix when
  implemented.

## 13. Open items and explicit deferrals

- **No hardware attestation:** TPM/Secure Boot or hardware-bound keys are not
  required or verified in this slice; see
  [hardware and node attestation](hardware-node-attestation.spec.md).
- **Screenless devices (DEC-6 resolved 2026-12-31):** self-provisioned/Entrance
  A devices use a host-bound single-device token via `enrollment.token_file`
  and activate immediately with no recognition step. Image devices always use a
  batch token; the device writes code and label to `/dev/console`
  (ttyS0+tty1), journal, status file `<state>/enrollment-status.json` (mode
  `0644`, secret-free: state, code, label, node_id, coordinator id,
  pending_expires_at, last error code) and an `enrollment_local_state` event on
  every state change, and the status/console line is
  `nod-enroll: state=<state> code=<code|-> label="<label>" node=<first 12 hex>
  expires=<rfc3339|->`. With no output at all, onboard one device at a time:
  exactly one new pending entry appears with `first_seen_at` at boot and is
  accepted by `node_id`, never by code. LED/QR/local page/audio/printed label
  read the status file and live out of core; the dashboard in the separate
  service repository reads the list operation. There is no core pairing UI.
  Display-code and other recognition UX beyond this contract remain out of
  core. Hardware attestation and hardware-serial labels are deferred.
- **Operator configuration/profile assignment details:** acceptance records an
  optional hostname and opaque `profile` reference to an existing NixOS
  configuration/profile; it does not generate, edit or resolve configuration
  and M2.3 does not change that (its `nod.deviceProfile` module only provides
  typed host-side container profile options). Automatic configuration/profile
  resolution and generation are CFG-3/M3.1; the hosted dashboard interaction is
  in the separate service repository. Deployment still requires a matching
  fleet host configuration, policy, permits/authority and (where enabled)
  ADR-091 authorization.
- **Backup/restore procedure:** back up
  `<state>/private/enrollment-registry.json` together with the coordinator node
  identity key (`<state>/private/node.key`), treating both as
  security-sensitive state (private permissions, encrypted/offline copies).
  Restore offline with the coordinator stopped using an atomic file replace of
  both files; never edit or merge registry JSON by hand. Restoring an older
  registry can re-enable tokens consumed after that backup until
  expiry/use/revocation state is restored; operators must understand that risk
  and revoke or replace all unexpired tokens (or wait for expiry) after a
  restore. No registry rollback-generation anti-replay is part of this slice.
  The runbook is documented in `docs/reference/configuration.md` and the
  embedded agent guide.
- **Sybil/rate-limit limits:** per-node-id rate limiting and pending/token caps
  are the only abuse bounds without attestation; hosted quotas remain outside
  core (ADR-069 boundary).
- **Lost token recovery:** token credentials are not recoverable from the
  coordinator after issuance; operators revoke and issue a new token.
- **Honest limits:** the dashboard/pairing UI lives in the separate service
  repository; hardware attestation and hardware-serial labels are deferred;
  profile resolution/assignment generation is CFG-3/M3.1 (the M2.3
  `nod.deviceProfile` module provides host-side options only); there is no
  multi-coordinator registry federation; qcow2 seed-token delivery is not
  supported (seed semantics apply to the installer raw/medium path).
