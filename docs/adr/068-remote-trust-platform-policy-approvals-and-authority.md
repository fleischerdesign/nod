# ADR-068: Remote Trust, Platform Policy, Signed Requests, Approvals and Authority

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution) for store-path trust**
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-051 (governance policy and actor audit), ADR-052 (enforceable daemon ownership), ADR-059 (policy composition)
- **Related:** ADR-058 (agent actors), ADR-060 (approvals and state layout), ADR-061 (signed audit chain), ADR-064 (identity/protocol), ADR-069 (coordinator worker), [node-protocol-identity-and-trust.spec.md](../spec/node-protocol-identity-and-trust.spec.md), [approvals-and-state-layout.spec.md](../spec/approvals-and-state-layout.spec.md), [coordinator-authority-and-harness.spec.md](../spec/coordinator-authority-and-harness.spec.md)


> **Amended 2026-12-27 (ADR-084):** store-path distribution adds its own
> explicit local trust policy (`[store.trust]`: trusted source nodes, Nix keys,
> revoked keys, manifest/Nix signature requirements) and serving grants
> (`[peers.<name>].store_serve`), enforced per request on signed pages/
> manifests/chunks without a hash-only oracle. Strict CA validation binds
> canonical CA fields to the store-path derivation/NAR hash and requires raw
> content-digest proof for flat/text CA paths; local identity lifecycle state
> rejects revoked/non-active/expired-rotation source nodes; denied requests
> use bounded denial events/global rate accounting. Iroh endpoint tickets are
> public addressing metadata, not private credentials. Node identity/handshake/
> tenant/revocation/replay/audit rules below remain the transport/identity
> substrate.

## Context

I2 introduced identity and protocol primitives; I6 needed the enforcement
layer for remote/platform/peer access: generic principals and signed requests,
a signed platform policy layer, single-use approval assertions, audit
forwarding and desired-state authority/leases with epochs. The core must not
know any SaaS identity provider/tenant database: it accepts generic principals,
trust anchors and signed documents as configuration/input and enforces them on
both the node protocol server and the coordinator/worker side.

## Decision

### 1. Generic principals and signatures

`domain::trust` defines:

- `Principal { kind: local_user|local_agent|platform|node, id, tenant?, roles,
  uid?, owner_user?, groups, node_id? }` with validation per kind
  (`platform:<tenant>/<subject>` display id, platform requires a tenant;
  node id must be a valid NodeId and equal `node_id` hex; local user/agent
  must not carry tenant/node id) and pattern matching for `*`, `platform:*`,
  `platform:<tenant>/<subject>`, `platform:<tenant>/*`, `role:<role>`,
  `node:<hex>`, `node:*`, plus actor patterns `user:`, `uid:`, `group:`,
  `agent:`. `Principal::from_actor`/`as_actor` bridge local actors; an
  `Agent` actor maps to a `local_agent` principal.
- `Actor` actor chains (1..=32 principals) carry tenant bindings that must
  equal the request tenant. `SignedRequest { request_id, operation,
  capability, target, plan_hash?, authority_epoch?, tenant?, trust_domain?,
  actor_chain, delegation_grant?, approval_assertion?, issued_at, deadline,
  nonce, signer, signature }` binds operation/capability/target/plan/epoch/
  tenant/domain and requires a deadline after issue time.
- `SignedRequest::verify` checks the signature over canonical JSON without
  signature, time window (60 s future clock skew allowed), expected scope,
  trust anchor and delegation rules:
  - A direct anchor signer needs no grant.
  - A non-anchor signer requires a valid `DelegationGrant` signed by a
    configured anchor; grant binds `grant_id`, issuer principal/node id,
    subject principal, capability, target, optional operation/plan hash,
    tenant/trust domain, optional authority epoch, window, nonce and
    `single_use`. The grant subject must appear in the actor chain; the last
    actor must equal the grant subject, be a `node` principal and match the
    request signer (preventing a non-anchor from acting as a platform
    principal through delegation). Stale/unknown/wrong-scope grants fail.
  - `ApprovalAssertion { approval_id, requester?, approver, capability,
    plan_hash, tenant?, trust_domain?, issued_at, expires_at, nonce, signer,
    signature }` is verified against anchors, time/scope/tenant/domain, and
    requires the approver to be distinct from the requester when a requester
    is present (`ApprovalInvalid` -> `policy.approval_invalid` with
    `self_approval` reason in mappings).
- `ReplayGuard` and `ConsumedGrantSet` are bounded nonce/grant-id caches with
  expiry pruning and capacity limits (default 8192); replay, duplicate
  single-use grants or a full cache are typed `TrustError`/policy failures.

### 2. Remote security enforcement

`application::remote_security::RemoteSecurityService` wires the persisted
identity/authority/approval/platform-policy stores and node configuration:

- `verify_peer_handshake` verifies tenant/trust-domain binding, signer
  lifecycle (not revoked, enrollment active if enrolled, anchor or accepted
  node) and is called by the node protocol server after `NodeHello` signature
  verification.
- `authorize_signed_request` (and `_claims` when the outer message signature
  was already verified) checks binding, signer lifecycle (signer, grant
  issuer, assertion signer, node principals in actor chain), identity
  lifecycle, assertion verification/approver policy/requester binding,
  delegated request policy via explicit peer grant, plan requirement,
  approval assertion requirement, authority epoch validation against the
  persisted authority state, request nonce replay, single-use grant
  consumption and approval assertion consumption (persisted, single-use,
  audited as `approval`). The acting principal is the last actor in the
  chain; remote policy evaluation uses `PolicySet::evaluate_peer_candidates`
  with capability alias mapping (node capability -> catalog capability, e.g.
  `exec.activate` -> `deploy_apply`) so local policy grants work with either
  idiom. Default policy effects never grant peer access: an explicit matching
  grant is required in every document that matches.
- Remote policy also enforces `plan.required`, `policy.approval_required`,
  `policy.denied`, closed windows and `policy.replay`/`policy.duplicate_grant`
  errors; a revoked/disabled signer fails auth.

### 3. Platform policy, trust and identity updates

- `apply_policy_update` verifies `SignedPolicyLayer` against configured
  policy trust anchors (or identity trust anchors), tenant/trust-domain,
  time/version/nonce, rejects a version not greater than the stored platform
  policy, persists `<state>/private/platform-policy.json` and audits as
  `policy`. `load_platform_layer` verifies the stored layer at startup/reload;
  invalid/expired state fails closed. The node protocol `PolicyUpdate` message
  applies it and swaps the live policy slot with the composed platform layer.
- `apply_trust_update` verifies a signed anchor update against a current
  anchor, tenant/domain, monotonic version and nonce before persisting.
- `apply_rotation` verifies the dual-signed rotation statement and applies
  the overlap window atomically; `apply_revocation_list` verifies issuer
  anchor/tenant/domain/expiry and applies entries monotonically; identity
  administration (`enrollment`, `rotation`, `revocation`, `trust`) is audited.
- `apply_desired_state` verifies a signed `DesiredStateUpdate` (tenant/domain,
  authority signer rules below, nonce, version/epoch), computes the canonical
  desired-state digest, applies `AuthorityState::apply_desired_state` and
  audits as `authority`. `renew_lease`/`revoke_lease` verify and apply lease
  intents, auditing as `authority`.
- Authority signer rules by configured `authority.kind`: `coordinator`
  requires the configured coordinator node id; `platform` requires a trust
  anchor and matching tenant when set; `local_gitops` requires a trust anchor;
  with no configured authority the signer must be a trust anchor. Authority
  state enforces monotonic epoch/version, rejects stale epoch/version and
  lease conflicts, allows takeover after lease expiry and clears a lease when
  a higher epoch is applied. Tenant/domain mismatches are refused.

### 4. Approval assertions and audit forwarding integration

- Platform-signed approval assertions are validated in `enforce_destructive`
  (application governance) and by `RemoteSecurityService`; `PrivateApprovalStore`
  persists consumed assertion ids (`consumed_assertions`) so replays fail
  `used` across restarts, alongside single-use daemon approvals (ADR-060).
- `AuditForwardService` signs each local audit entry as a `SignedAuditRecord`
  `{node_id, sequence, entry, signature}` and buffers in a bounded outbox
  (default 4096). `next_batch(max_records)` builds a contiguous `AuditForward`
  batch; `accept_forward` verifies batch signatures/expected peer and
  contiguous sequences, rejects gaps/corruption with
  `audit.forward_invalid`, records the highest sequence per node, collects
  entries (bounded 4096) and returns `AuditAck {batch_id, through_sequence,
  accepted, error?}`; replayed/old sequences get a no-op ack. A rejected ack
  (`accepted: false`) is `audit.forward_rejected`.
- `AuditForwarder` keeps a stable pending batch and retries the same batch
  until acknowledged; `run_audit_forward_loop` flushes on the interval,
  applies bounded exponential backoff on errors (initial/max configured) and
  attempts a bounded final drain on shutdown. The node daemon starts the loop
  when `[audit.forward].peer` names a configured peer with an Iroh endpoint;
  the peer must have `transport.iroh` enabled and a node keypair. Configuration
  `[audit.forward]`: `peer`, `interval_secs` (default 5), `max_records`
  (default 64, 1..=1024), `retry_backoff_secs` (default 5), `max_backoff_secs`
  (default 300, >= initial); NixOS module exposes the same options.
- Audit entries carry correlation ids/actor chains/executor/capability/plan/
  approval fields so a forwarded record can be traced back; audit forwarding
  administration is audited.

### 5. Node protocol server enforcement

`NodeProtocolServer` verifies the handshake, then processes messages through
the security service: `OperationRequest` verifies signature (outer message),
converts to a `SignedRequest` and authorizes before executing the capability;
`PolicyUpdate`, `TrustUpdate`, `KeyRotation`, `KeyRevocation`,
`DesiredStateUpdate`, `LeaseRenew`, `LeaseRevoke` apply through the service;
`AuditForward` is accepted by the node's forwarder or rejected with
`audit.forward_unavailable`; unknown messages close the stream with a protocol
error. Default is deny: only configured anchors/peers can handshake and only
effective capabilities execute.

## Consequences

- Nodes and coordinator workers can authorize remote/platform/peer requests
  from generic signed documents and anchors without any SaaS identity product
  in the core.
- Delegation is scoped, expiring, signed and optionally single-use; actor
  chains and nonce/grant caches make replay and privilege confusion explicit
  failures.
- Platform policy can tighten local policy and is versioned/expiring; a stale
  or forged layer fails closed.
- Desired state has one authority per host with fencing epochs/leases, and
  lease takeover after expiry works without split-brain.
- Audit forwarding is reliable across coordinator outages with bounded memory
  and acknowledges contiguous signed batches; loss/corruption is detectable.

## Rejected alternatives

- **Trust the transport or negotiated peer identity for authorization** — a
  connected peer still needs a signed authority chain and explicit local
  policy grant; capabilities are never negotiated between peers.
- **Implicit default-allow for platform/peer principals** — policy default
  effects never grant remote access; explicit grants are required in every
  matching document.
- **In-memory-only approvals/assertions or grants** — a restart would allow
  replay; consumed assertions/grants and authority state persist in private
  storage.
- **Global mutable authority token without epochs** — split-brain writers
  could overwrite each other; monotonic epochs/versions plus leases serialize
  authority.
- **Synchronous audit forwarding without buffering/acks** — coordinator
  outages would drop records; bounded outbox + retry + ack preserves ordering.

## Implementation

`domain/trust.rs`, `domain/authority.rs`, `domain/audit_forward.rs`,
`application/remote_security.rs`, `application/governance.rs`,
`infrastructure/state/{authority_store,platform_policy_store,approval_store}.rs`,
`nod-infrastructure/src/node_protocol.rs`, `nod-node/src/daemon/runtime.rs`
(audit forwarder loop, remote security wiring) and
`tests/nixos/vm-fleet.nix`/`coordinator_iroh.rs`. See
[node-protocol-identity-and-trust.spec.md](../spec/node-protocol-identity-and-trust.spec.md),
[approvals-and-state-layout.spec.md](../spec/approvals-and-state-layout.spec.md),
[signed-audit-chain.spec.md](../spec/signed-audit-chain.spec.md) and
[coordinator-authority-and-harness.spec.md](../spec/coordinator-authority-and-harness.spec.md).
