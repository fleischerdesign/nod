# nod — Node Protocol, Identity Lifecycle and Remote Trust Specification

> Gherkin feature specification for ADR-064 and ADR-068
> (`../adr/064-node-protocol-and-ed25519-identity.md`,
> `../adr/068-remote-trust-platform-policy-approvals-and-authority.md`),
> extended by ADR-079 for the optional `gitops-permit-v1` message pair and
> ADR-081 for the optional `build-graph-v1` distributed build message set
> (`../adr/081-distributed-build-leases-fencing-protocol-and-config.md`):
> canonical framing/messages, signed handshake, Ed25519 identity/enrollment/
> rotation/revocation, principals/signed requests/grants/approval assertions,
> replay guards and protocol server enforcement. Scenarios are observable
> against `nod-protocol`, `nod-domain` and in-process transport fixtures; no
> real network is required. Full permit verification/worker/coordinator
> behavior is specified in
> [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md); distributed
> build worker/campaign behavior is in
> [distributed-build-core.spec.md](distributed-build-core.spec.md).

---

## Feature: Canonical framing and message validation

```gherkin
@protocol @codec @adr-064
Feature: Frames are canonical, bounded and strictly validated

  Scenario: encode/decode frames round-trip deterministically
    Given a protocol message
    When it is encoded
    Then it is canonical JSON with a 4-byte big-endian length prefix
    And encoding the same value twice yields identical bytes
    And decoding returns the same value

  Scenario: malformed frames are rejected
    Given truncated/zero-length/oversized/ trailing-byte frames
    When decoding runs
    Then it fails with the stable failure (`InvalidFrame`, `FrameTooLarge` or
      canonical error)
    And non-canonical JSON is rejected
    And limits cap frame at 8 MiB, depth 32, strings 2 MiB and collections
      4096

  Scenario: envelopes validate protocol version and message payload
    Then an envelope carries protocol_version, message_id, optional
      correlation_id, sent_at and message
    And unsupported protocol versions and invalid payloads are rejected

  Scenario: protocol error bodies are stable and sanitized
    Then kinds are auth, policy, plan, approval, capability, transport,
      conflict, unavailable, timeout, internal
    And error bodies carry kind/code/message/retryable and optional hint/details
    And secret/token/password/credential/private-key detail keys are removed
      and long strings truncated before serialization
```

---

## Feature: Version/feature negotiation, cancellation and idempotency

```gherkin
@protocol @semantics @adr-064
Feature: Session negotiation and operation semantics are deterministic

  Scenario: highest common protocol version and sorted feature intersection
    Then negotiating offers [1,2] against supported [1] selects 1
    And feature negotiation returns the sorted intersection and requires all
      required features
    And a missing required feature fails

  Scenario: safe cancellation defers inside critical sections
    Given a running operation inside activate/rollback/import/artifact_verify/
      build critical section
    When cancellation is requested
    Then it is deferred until leaving the critical section
    And the final state is reported as cancelled at a safe point
    And outside a critical section cancellation is immediate
    And a finished operation returns already-finished

  Scenario: in-flight limits and deadlines
    Then per-peer and per-capability in-flight limits reject excess work
    And slots are released on completion
    And deadlines in the past return timeout

  Scenario: operation journal deduplicates requests with bounded retention
    Given an operation journal (4096 records, 24h retention)
    When a request begins with operation id and idempotency key
    Then a duplicate in-progress returns InProgress, and a finished duplicate
      returns the recorded result/error/cancelled state
    And reusing an idempotency key for a different operation is a conflict
    And capacity is bounded and expired records are pruned
```

---

## Feature: Signed handshake

```gherkin
@protocol @handshake @adr-064
Feature: Peers prove NodeId possession and bind the session transcript

  Scenario: three-message signed transcript
    Given initiator NodeHello with protocol versions, node id, tenant/domain,
      labels, capabilities, features, limits, nonce and deadline
    When the responder verifies hello and replies NodeHelloAck
    And the initiator sends HandshakeFinish
    Then signatures cover all fields except signature
    And ack binds the hello digest, initiator nonce, selected version,
      negotiated features, responder nonce and session parameters
    And finish signs both nonces and the ack digest
    And tenant/trust-domain and required features must match expectations

  Scenario Outline: handshake tampering is rejected
    Given a handshake with `<problem>`
    When verification runs
    Then it fails with `<error>`

    Examples:
      | problem                         | error                  |
      | wrong signature                 | InvalidSignature       |
      | responder not an anchor         | UnknownAnchor          |
      | expired deadline                | Expired                |
      | no common version               | UnsupportedVersion     |
      | missing required feature        | MissingFeature         |
      | tenant mismatch                 | TenantMismatch         |
      | trust domain mismatch           | TrustDomainMismatch    |
      | tampered digest/nonce/selection | TranscriptMismatch     |
```

---

## Feature: Signed GitOps pull permits (gitops-permit-v1)

```gherkin
@protocol @gitops-permit @adr-064
Feature: Optional signed pull-permit messages are negotiated and target-verified

  Scenario: gitops-permit-v1 is an optional feature
    Given the protocol advertises capabilities-v1 as required plus cache-peer-v1
      and gitops-permit-v1 as optional features
    When an older peer offers only capabilities-v1
    Then negotiation succeeds with capabilities-v1 only
    And a newer peer negotiating gitops-permit-v1 may receive GitOpsPermit messages

  Scenario: unnegotiated permits are rejected with a typed error
    Given a session that did not negotiate gitops-permit-v1
    When GitOpsPermit is sent over it
    Then the server rejects it with capability.version_mismatch
    And the client refuses to send before messaging when its ack lacks the feature

  Scenario: GitOpsPermit and GitOpsPermitAck round-trip and validate
    Then GitOpsPermit carries permit_id, plan_hash, revision, target_host,
      action, expected_closure, artifact_sources (node_id, source_ticket,
      manifest_hash), authority_epoch, sequence, tenant/trust_domain,
      issued_at/expires_at, nonce, signer and signature
    And artifact sources are ordered and bounded
    And GitOpsPermitAck carries permit_id, accepted, queued, authority_epoch,
      sequence and optional rejection code/message
    And tampering with signed fields fails verification
    And JSON Schemas are generated for both messages and included in the
      envelope/message schema snapshots

  Scenario: target verifies permits before queueing
    Given a configured pull runtime and authority
    When a permit arrives from an authenticated peer
    Then the target verifies signature, tenant/trust-domain, authorized signer,
      peer binding, target host, allowed action, duplicate id, monotonic
      epoch/sequence, expiry and nonce replay
    And rejected permits never enter the private queue
    And accepted permits are persisted atomically and acknowledged as queued
```

---

## Feature: Signed distributed build messages (build-graph-v1)

```gherkin
@protocol @build @adr-081
Feature: Optional signed build-graph-v1 messages are negotiated and verified

  Scenario: build-graph-v1 is an optional feature
    Given the protocol advertises capabilities-v1 as required plus
      cache-peer-v1, gitops-permit-v1 and build-graph-v1 as optional features
    When an older peer offers only capabilities-v1
    Then negotiation succeeds with capabilities-v1 only
    And a newer peer negotiating build-graph-v1 may exchange build messages
    And the legacy build_request/build_result variants keep their existing wire
      tags and schemas

  Scenario: unnegotiated build messages are rejected with a typed error
    Given a session that did not negotiate build-graph-v1
    When a BuildLease/BuildClaim/BuildProgress/BuildCancel/BuildStepResult is
      sent over it
    Then the transport/server rejects it with capability.version_mismatch
    And the client refuses to send before messaging when its ack lacks the
      feature (no silent downgrade)

  Scenario: build messages are canonical, signed and validated
    Then build_lease (BuildLease) carries schema version, lease/campaign ids,
      plan_hash, graph_digest, ordered step refs with action/input digests and
      requirements, input refs, verification mode, coordinator/builder ids,
      authority id/epoch/sequence, fencing token, nonce, issued/expires times,
      policy constraints, optional graph_ref/tenant/trust_domain and signature
    And build_lease_ack (BuildLeaseAck) carries acceptance/queueing, typed
      reason code/detail, echoed fencing/epoch/sequence, optional renewed
      expiry, binding/nonce/validity and builder signature
    And build_claim (BuildClaim) carries claim id, builder id, available
      slots, adapters/platforms/features/verification modes, binding/nonce/
      validity and signature
    And build_progress (BuildProgress) carries lease/campaign/builder/
      authority/fencing, monotonic progress_seq, phase, optional percent/
      detail, renew_requested/requested_expires_at, nonce/validity and
      signature
    And build_cancel (BuildCancel) carries lease/campaign/step ids,
      coordinator/authority/fencing, bounded reason, nonce/validity and
      signature
    And build_step_result (BuildStepResult) carries graph/plan/step/attempt,
      optional lease/fencing/authority/binding, builder id, terminal status,
      signed per-output evidence, optional typed failure/usage/GC roots,
      completion time, nonce/expiry and builder signature
    And build_step_result_ack (BuildStepResultAck) carries campaign/step/
      attempt, optional lease/fencing, accepted/duplicate, typed code/message,
      binding/nonce/validity, coordinator id and signature
    And every message is strict canonical JSON with bounded collections,
      deny_unknown_fields, Ed25519 signature over canonical fields excluding
      signature, tenant/trust-domain, nonce replay and clock-skew validation
    And tampering, malformed/unknown fields, oversized/truncated frames and
      stale epochs/fencing are rejected typed
    And JSON Schemas for every message are included in the protocol
      envelope/message schema snapshots
    And large graph/evidence/log payloads are content-addressed references,
      never inline in signed frames
```

---

## Feature: Principal identity and signed requests

```gherkin
@trust @principal @adr-068
Feature: Principals and signed requests carry verifiable authority

  Scenario: principal kinds validate
    Then local user/agent principals must not carry tenant or node id
    And platform principals require a non-empty tenant and no node id
    And node principals require a node id equal to their hex id
    And display ids are `user:<name>`, `agent:<name>`,
      `platform:<tenant>/<subject>`, `node:<hex>`
    And actor conversion preserves uid/groups/owner

  Scenario: policy patterns match principals and actors
    Then patterns cover `*`, `platform:*`, `platform:<tenant>/<subject>`,
      `platform:<tenant>/*`, `role:<role>`, `node:<hex>`, `node:*`, `user:`,
      `uid:`, `group:` and `agent:`
    And malformed patterns are invalid

  Scenario: direct signed request verifies
    Given an actor chain, operation/capability/target/plan/tenant/domain/
      epoch scope and deadline
    When signed by a trust anchor
    Then verification returns the verified signer/request id
    And signature, scope, tenant/domain, plan, epoch and deadline mismatches
      fail with typed TrustError

  Scenario: non-anchor requires a delegation grant
    Given a request signed by a non-anchor node principal
    Then no grant fails GrantRequired
    With a valid anchor-signed grant whose subject is the last actor/signer:
      the request verifies and reports the grant id/single_use flag
    And a grant with wrong tenant/plan/scope/unknown issuer or non-node
      delegated subject is rejected
    And a non-anchor cannot delegate a grant to a platform subject

  Scenario: approval assertions are verified and distinct
    Given an approval assertion with requester, approver, capability, plan,
      tenant/domain, window, nonce and signer
    Then signature/anchor/time/scope/tenant/domain must verify
    And an approver with the same identity as requester fails with
      self-approval
    And a self-approved assertion is rejected

  Scenario: replay and single-use guards are bounded and expire
    Then repeated nonces fail Replay
    And a repeated single-use grant id fails DuplicateGrant
    And capacity overflow fails ReplayCacheFull
    And entries expire/prune at their expiry
```

---

## Feature: Identity enrollment, rotation and revocation

```gherkin
@identity @adr-064
Feature: Node identity has an explicit enrollment, rotation and revocation lifecycle

  Scenario: a node keypair is Ed25519 and secret-redacted
    Then NodeId is the public key as 64 lowercase hex characters
    And keypairs redact secrets in Debug and never serialize the secret
    And secrets are zeroed on drop
    And the key file is 0600 and rejects symlinks/insecure permissions

  Scenario: enrollment consumes a signed one-time token
    Given a coordinator-signed enrollment token pinned to coordinator node id
    And a node-signed enrollment request with hostname, labels, tenant/domain
      and nonce
    When the node enrolls
    Then the token/request signatures, coordinator pin, tenant/domain, expiry
      and token id match are verified
    And the used token is retained for replay checks (bounded 4096)
    And the node is active with its hostname/labels
    And duplicate active node id/hostname or tag/tenant/domain mismatch fails
      explicitly
    And reusing the token fails as already used

  Scenario: re-enrollment/reimage replaces and revokes the old key
    Given an active hostname with old key K1
    When the hostname re-enrolls with new key K2
    Then K1 is marked revoked and replaced by K2 in trust state
    And a previously revoked key cannot be reactivated by re-enrollment

  Scenario: rotation is dual-signed with monotonic sequence and overlap
    Given a rotation statement signed by old and new keys
    Then both signatures, hostname, tenant/domain, window and overlap bounds
      verify
    And applying it makes new active and keeps old valid only through overlap
    And stale sequence, replayed statement, non-active old key or rollback to
      previous key is rejected

  Scenario: revocation lists are signed, monotonic and expiring
    Given a revocation list with version, optional tenant/domain, issuer
      anchor, expiry and entries
    Then duplicate entries, empty reasons or >4096 entries are invalid
    And verification requires issuer anchor, tenant/domain, issue/expiry window
    And entries take effect at grace_until or immediately when grace unset
    And stale versions, expired lists and revoked keys fail closed
    And local admin can revoke a key without a remote signature

  Scenario: trust and revocation updates are strict
    Then trust anchor updates require a current anchor signer, tenant/domain,
      increasing version and fresh nonce
    And stale trust updates/revocation versions fail closed
    And identity/trust state persists privately
```

---

## Feature: Protocol enforcement and signed control updates

```gherkin
@protocol @security @adr-068
Feature: The node protocol enforces identity, policy, approval, authority and audit rules

  Scenario: default-deny peer access
    Given a handshake from an unconfigured node
    Then handshake/security rejects it before operations
    When a configured peer sends an OperationRequest
    Then the outer signature, peer binding, signer lifecycle, scope, explicit
      peer policy grant, plan/approval requirements, epoch and replay checks
      run before capability execution
    And denial returns typed operation errors and closes unauthorized streams

  Scenario: signed policy/trust/identity updates over the protocol
    Given a signed PolicyUpdate from a configured anchor with newer version
    Then it is verified, persisted and applied to the live policy slot
    And TrustUpdate, KeyRotation, KeyRevocation, DesiredStateUpdate,
      LeaseRenew and LeaseRevoke apply through the remote security service
      with typed errors on failure

  Scenario: desired state requires configured authority signer
    Given authority kind coordinator with configured coordinator node id
    Then only that signer is accepted
    Given platform authority with tenant
    Then only a trusted anchor of that tenant is accepted
    Given local_gitops
    Then a trusted anchor signer is accepted
    And without configured authority a trust anchor is required

  Scenario: authority state enforces epoch/version/lease fencing
    Then desired-state versions and authority epochs are monotonic
    And stale epochs/versions fail with `authority.stale_epoch`/
      `authority.stale_version`
    And an active lease held by another node/signer fails with
      `authority.lease_conflict`
    And an expired lease allows takeover
    And a higher authority epoch supersedes and clears a lower-epoch lease

  Scenario: audit forwarding over the protocol
    Given a signed AuditForward batch from an expected peer
    Then the node verifies and acknowledges it or returns a rejected ack
      (`audit.forward_invalid` / `audit.forward_unavailable`)
```
