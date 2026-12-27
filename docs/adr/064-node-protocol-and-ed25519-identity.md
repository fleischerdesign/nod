# ADR-064: Node Protocol and Ed25519 Identity Lifecycle

- **Status:** Accepted — **amended by ADR-079/081/084**
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-047 (machine interface contract / error taxonomy), ADR-048 (daemon runtime and control protocol)
- **Related:** ADR-058 (agent credentials), ADR-059 (policy composition), ADR-063 (capability model), ADR-065 (Iroh transport), ADR-068 (remote trust and authority), [node-protocol-identity-and-trust.spec.md](../spec/node-protocol-identity-and-trust.spec.md)


> **Amended 2026-12-27 (ADR-084):** the message set carries the shared
> `store-path-v1` closure/manifest/chunk messages; optional features are
> `store-path-v1`, `gitops-permit-v2` and `build-graph-v2` (previous cache
> peer/permit/build feature names and old artifact manifest/pull/chunk/verify/
> blob-serve wire types are removed). Store-path stream writes time out after
> 30 seconds and active streams keep their connection open despite the idle
> timer (stale reused client connections are retried once after eviction);
> closure page signing binds `serving_node_id` before signing. Iroh endpoint
> tickets are public addressing metadata, not private keys/credentials. Safe
> cancellation critical sections are activate/rollback/import/build.
> Identity/handshake/replay/semantics below are unchanged.

## Context

Remote execution previously used SSH plus ad hoc command/exit-code handling.
The Iroh migration required a transport-neutral protocol that works identically
over Iroh, an optional TLS gateway fallback, the in-process/UDS test
transports, and future platform transports; it must carry typed operations,
progress, subscriptions, artifacts, audit forwarding, desired state and
authority messages; authenticate nodes and requests without negotiating
authority; survive version skew, replay, duplicate requests, cancellations and
bounds; and keep node identity material private and rotatable/revocable.

## Decision

### 1. `nod-node/1` protocol crate

`crates/nod-protocol` is transport-neutral (no Iroh/HTTP/socket types):

- Versioned protocol family `nod-node`, major version 1 (negative margin for
  unknown message tags). Canonical JSON encoding with strict limits (max frame
  8 MiB, depth 32, string 2 MiB, collection 4096); framing is a 4-byte
  big-endian length prefix or payload helpers over transports that already
  frame. Decoding rejects non-canonical JSON, trailing/truncated frames,
  oversized frames and unknown fields.
- `Envelope { protocol_version, message_id, correlation_id?, sent_at, message }`
  with validation of protocol version and payload.
- Messages cover: `Hello`/`HelloAck`/`HandshakeFinish`, capability get/update,
  heartbeat/presence, config/policy/trust updates, enrollment request/response,
  rotation and revocation, operation request/accepted/progress/result/error/
  cancel/cancelled, event subscribe/message/unsubscribe/subscription accepted/
  closed, store closure page/manifest/chunk messages (`store-path-v1`), build
  request/result and signed build lease/claim/progress/cancel/step-result
  messages (`build-graph-v2`), signed pull permit/ack (`gitops-permit-v2`),
  audit record/forward/ack, desired-state update/ack, lease renew/revoke/ack,
  health probe/result. Old artifact manifest/pull/chunk/verify/blob-serve wire
  messages and cache-specific peer messages/features are removed.
- `ProtocolErrorBody { kind, code, message, retryable, hint?, details? }` with
  kinds `auth|policy|plan|approval|capability|transport|conflict|unavailable|
  timeout|internal`; conversion from the catalog `NodError`/`ApiError` keeps
  stable codes/retryability and sanitizes detail keys/longs. Secrets/tokens
  never appear in errors or logs.
- Pure semantics: version negotiation selects the highest common supported
  version; feature negotiation returns the sorted intersection and requires
  every required feature; deadline checks; safe cancellation state machine
  with critical sections (activate, rollback, import, build)
  where cancellation is deferred to a safe point and final state is reported;
  in-flight limiter per peer/capability; idempotency journal (ADR-063
  semantics) with bounded 4096 records/24 h retention keyed by peer and
  idempotency key, returning recorded in-progress/result/error for duplicates
  and rejecting conflicting key reuse.

### 2. Handshake and message authentication

Protocol handshake is a signed three-message transcript:

1. Initiator `NodeHello { protocol_versions, node_id, tenant?, trust_domain?,
   labels, capabilities, features, limits, nonce, deadline, signature }`.
2. Responder `NodeHelloAck` with its own node id/nonce, selected version,
   negotiated features, session parameters (`heartbeat_interval_secs`,
   `idle_timeout_secs`, `max_in_flight`), initiator nonce, hello digest and
   signature.
3. Initiator `HandshakeFinish` signing both nonces and the ack digest.

Each party verifies the peer signature, trust anchor/anchor pin, tenant/trust
domain binding, deadline, version/feature negotiation and transcript digests.
Nonces and deadlines feed replay guards (bounded, default 8192 entries) and
control messages carry fresh nonces; request replay is rejected across
reconnects by the remote security service (ADR-068). Session parameters and
node capabilities/limits are negotiated metadata only: authority is never
negotiated.

Capability execution uses `OperationRequest { operation_id, idempotency_key,
capability, capability_version?, target, arguments, actor_chain,
delegation_grant?, plan_hash?, approval_assertion?, authority_epoch?, tenant,
trust_domain, issued_at, nonce, signer, deadline, signature }`; the server
verifies the signature and the full remote security policy (ADR-068), checks
the advertised capability/version, then streams `OperationAccepted`/progress/
result or typed `OperationError`. The client rejects mismatched result ids or
unexpected message types. Local execution records results in the bounded
operation journal in private state.

### 3. Node identity

- Identity is an Ed25519 keypair. `NodeId` is the 32-byte public key encoded
  as 64 lowercase hex characters; it is the same value as the Iroh
  `EndpointId`. `NodeKeypair` redacts the secret in `Debug`, never serializes
  it, and zeroes the secret on drop.
- The key is stored in private state (`<state>/private/node.key`, mode
  `0600`; symlinks/directories/world- or group-readable files are rejected).
  Key generation uses OS randomness. A pinned `identity.node_id` must match
  the loaded/generated key.
- Enrollment uses a coordinator-signed one-time `EnrollmentToken { token_id,
  tenant, trust_domain, coordinator_node_id, issued_at, expires_at, nonce,
  signature }` with the coordinator node id pinned in node config/token
  verification. The node signs an `EnrollmentRequest` with its key and
  registers hostname, labels, tenant/trust domain. The enrollment registry
  tracks active/revoked/decommissioned nodes, hostname index and bounded used
  token set (4096). Duplicate active node id/hostname collisions are explicit
  errors. Re-enrollment/reimage (`reenroll_replace`) registers a new key for
  the hostname and revokes the old key; a revoked key cannot be reactivated;
  reusing a token fails as already used.
- Rotation is a dual-signed `RotationStatement` (old and new keys, monotonic
  sequence > 0, hostname, tenant/domain, issue/expiry and overlap deadline,
  fresh nonce). Applying it atomically keeps the old key valid only through
  the overlap window and rejects stale sequences, replayed statements and
  rolling back to the previous key.
- Revocation is a signed, versioned, expiring `RevocationList` with entries
  `{ node_id, revoked_at, grace_until?, reason }`; issuer must be a trust
  anchor and tenant/domain must match. Lists are monotonic in version, bounded
  (4096 entries), reject duplicates/expired/stale replay; entries take effect
  at `grace_until` (or immediately), and local admin can revoke locally
  without a remote signature.
- Trust state persists anchors, tenant/trust domain, per-hostname key
  lifecycles (active/previous/overlap/sequence), revocations and accepted
  revocation/trust versions in private `identity-state.json`. Trust anchor
  updates are signed and version-monotonic.

## Consequences

- One message/framing/error contract is shared by in-process tests, UDS, Iroh
  direct/relay and TLS fallback; conformance tests can run the same suite
  everywhere.
- Requests carry the full signed authorization context; a node can verify
  authentication, scope, policy, plan and approval locally without trusting
  the transport.
- Key rotation/revocation/re-enrollment have explicit state-machine rules and
  fail closed on replay, stale versions and revoked keys.
- Version/feature negotiation is explicit and forward-extensible; unknown
  features/messages are rejected rather than guessed.
- The protocol crate stays pure and vendor-neutral; Iroh/TLS/UDS adapters are
  infrastructure.

## Rejected alternatives

- **Reuse SSH as the protocol/transport** — removed by the migration; it
  requires an agent/daemon and port 22, has no multiplexed typed streams, and
  cannot provide the generic node identity/authorization model.
- **TOFU or transport-only authentication** — a relay or ARP-level attacker
  could impersonate a node; signed hello/ack/finish and pinned trust anchors
  bind NodeId possession and tenant/domain.
- **Unsigned actor-chain requests claiming a platform role** — any peer could
  self-authorize; requests and delegation grants are signed by the authority
  and verified against anchors (ADR-068).
- **Synchronous command/exit-code RPC only** — loses typed progress,
  subscriptions, store-path/artifact/audit/authority messages and safe cancellation.
- **Persist plaintext node keys or serialize keypairs** — leaks identity
  through config/schema/audit; the key stays in private state and only ids
  appear on the wire.

## Implementation

`crates/nod-protocol/src/{codec,messages,handshake,semantics,error,schemas}.rs`,
`nod-domain/src/identity.rs`, `nod-domain/src/idempotency.rs`,
`nod-infrastructure/src/identity_store.rs`,
`nod-infrastructure/src/crypto.rs`,
`nod-infrastructure/src/node_protocol.rs` (server/client enforcement),
`nod-node/src/local_api.rs` (local API capability execution), and schema
snapshots under `docs/reference/schemas/protocol/` and
`docs/reference/schemas/`. See
[node-protocol-identity-and-trust.spec.md](../spec/node-protocol-identity-and-trust.spec.md).
