# nod — Signed GitOps Pull Permits and Target-Side Pull Execution Specification

> Gherkin feature specification for ADR-079
> (`../adr/079-signed-pull-permits-and-target-execution.md`), amended by
> ADR-084 (store paths) and ADR-085 (restart-safe replay). It defines the
> `[gitops.pull]` target worker, optional `gitops-permit-v2` protocol messages,
> target verification/private queue, local execution under policy/trust/audit,
> store-closure acquisition/rollback preflight, coordinator send/poll/rollback/
> retry behavior, and the `pull_status` CLI/catalog/MCP surface (amended by
> ADR-084). Protocol framing/feature negotiation is in
> [node-protocol-identity-and-trust.spec.md](node-protocol-identity-and-trust.spec.md);
> rollout state/epochs are in
> [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md).

---

## Feature: Pull configuration and validation

```gherkin
@gitops @pull @config @adr-079
Feature: Pull executor configuration is strict and capability-gated

  Scenario: pull configuration
    Then `[gitops.pull]` has `enabled = false` and `actions = ["switch"]`
    And `actions` accepts a non-empty unique subset of
      `switch`, `test`, `boot` and `rollback`
    And an empty or duplicate action list fails config validation

  Scenario: capability and authority requirements
    Given `[gitops.pull] enabled = true`
    Then `desired.gitops` must be in `[capabilities].enabled`
    And `[authority]` must be configured
    And node identity and `[transport.iroh] enabled = true` are required
    And `store.pull`, `exec.health` and `exec.status` are required
    And `exec.activate` is required when any action other than `rollback` is
      listed
    And `exec.rollback` is required when `rollback` is listed
    And `[artifacts] enabled = true` is NOT required (store trust uses
      `[store.trust]`)
    And any missing requirement fails config validation naming the field or
      capability
    And a pull-only node needs no GitOps scope, flake path or sync lock
```

---

## Feature: Protocol messages and feature negotiation

```gherkin
@gitops @pull @protocol @adr-079 @adr-064
Feature: Pull permits are optional signed protocol messages

  Scenario: optional feature negotiation
    Then the node protocol advertises `capabilities-v1` as required and
      `store-path-v1`, `gitops-permit-v2` and `build-graph-v2` as optional
      features
    When an older peer offers only `capabilities-v1`
    Then negotiation succeeds without `gitops-permit-v2`
    And a newer peer may negotiate `gitops-permit-v2` to exchange permits

  Scenario: message shapes and canonical signing
    Then `GitOpsPermit` carries permit_id, plan_hash, revision, target_host,
      action, expected_closure, expected_closure_digest, ordered
      store_sources (max 8, each StoreClosureSource {node_id, source_ticket};
      tickets are public addressing metadata, not private keys/credentials),
      authority_epoch (> 0), sequence (> 0), optional tenant/trust_domain,
      issued_at, expires_at, nonce, signer and signature
    And fields are trimmed/bounded/control-free; expected_closure is a valid
      Nix store path (required for non-rollback; empty or valid for rollback);
      activation actions require a 64-hex expected_closure_digest and at least
      one store source; rollback permits allow empty/valid closure/digest and
      optional sources; expires_at is after issued_at
    And the signature is Ed25519 over canonical JSON excluding signature
    And `GitOpsPermitAck` carries permit_id, accepted, queued (queued implies
      accepted), authority_epoch, sequence and optional code/message
    And JSON Schemas exist for both messages and are part of message/envelope
      schema snapshots
    And tampering with signed fields fails verification and expired/not-yet-
      valid (beyond 60 s clock skew) permits are rejected

  Scenario: unnegotiated and mismatched sessions fail closed
    Given a session did not negotiate `gitops-permit-v2`
    When the client tries to send a permit
    Then the client refuses before sending with `capability.version_mismatch`
    When a server receives a permit on an unnegotiated session
    Then it returns a protocol error with code `capability.version_mismatch`
      and closes the stream
    And a mismatched acknowledgement permit_id or unexpected message is a
      protocol/transport error
```

---

## Feature: Target verification and private queue

```gherkin
@gitops @pull @verify @adr-079
Feature: A target verifies permits before queueing them

  Scenario: verification order and failures
    Given a configured target pull runtime and authority
    When a permit arrives from an authenticated peer
    Then it requires: configured pull runtime (`gitops.pull_not_configured`),
      allowed local action (`gitops.permit_action_not_allowed`), valid
      fields/signature/expiry (`gitops.permit_invalid`/`permit_signature`/
      `permit_expired`), tenant/trust-domain binding
      (`gitops.permit_binding`), authenticated peer == signer and authorized
      authority signer (`gitops.permit_signer`), target_host == local target
      (`gitops.permit_target_mismatch`), no duplicate permit id
      (`gitops.permit_duplicate`), epoch not older than accepted
      (`gitops.permit_stale_epoch`), sequence strictly greater than accepted
      (`gitops.permit_stale_sequence`) and nonce not replayed
    And authority signer rules follow `[authority]` (`coordinator` configured
      node id; `platform` trust anchor + matching tenant; `local_gitops` trust
      anchor; none requires trust anchor) and identity lifecycle
    And rejected permits never enter the private queue and emit
      `gitops_permit_rejected`

  Scenario: acceptance and private persistence
    When a permit passes verification
    Then `GitOpsPermitAck` returns accepted=true, queued=true with echoed epoch/
      sequence
    And the permit is persisted atomically in
      `<state-dir>/private/pull-permits.json` (schema version 2, mode 0600)
    And state carries target_host, authority_epoch, last_sequence,
      latest_permit, sequence-sorted pending, bounded executed_permit_ids
      (max 512), bounded results (max 256) and updated_at
    And accepting a higher authority epoch drops older-epoch pending permits
      into executed ids
    And an audit entry with operation `pull` and the signer actor is recorded
    And `gitops_permit_accepted` is emitted and the worker is notified

  Scenario: private state validation
    Given corrupt JSON, unsupported schema version, duplicate pending ids,
      non-monotonic pending sequences, epoch mismatch in pending permits,
      permit both pending and executed, duplicate/empty executed ids or
      target host mismatch
    Then loading/saving fails closed with `gitops.pull_state_invalid`
```

---

## Feature: Target pull worker execution

```gherkin
@gitops @pull @worker @adr-079
Feature: Accepted permits execute locally in sequence under policy and trust

  Scenario: ordered queue processing
    When the target pull worker runs
    Then it processes pending permits in sequence under runtime locking
    And it persists each terminal result and removes the processed permit from
      pending
    And duplicate permits are rejected by id/history; expired/stale permits do
      not execute

  Scenario: closure acquisition and verification
    Given an activation permit with ordered store sources and
      expected_closure_digest
    When the worker acquires the closure
    Then it invokes local `store.pull` with root=expected_closure,
      closure_digest=expected_closure_digest, ordered sources=store_sources and
      a bounded idempotency key (`gitops-permit-pull:<permit-id>`)
    And core store distribution enforces local `[store.trust].trusted_nodes`
      and tries permitted sources in order with per-path delta
    And the returned root and closure digest must equal the permit values
      (store.pull verifies source closure/manifest/chunk/NAR/trust)
    And a local policy denial fails at stage `policy` immediately without
      trying later sources
    And no source delivering the closure fails `gitops.pull_closure_unavailable`
    And activation never runs without a verified expected closure

  Scenario: optional rollback closure preflight
    Given a rollback permit carrying expected_closure, expected_closure_digest
      and/or store_sources
    When the worker processes the rollback
    Then with digest+closure+sources it delta-pulls/verifies the previous
      closure before `exec.rollback`
    And with digest+closure but no sources it verifies the local closure
      summary digest before `exec.rollback`
    And failure fails the permit `gitops.pull_closure_unavailable` at stage
      `pull` without touching the current generation
    And an empty/absent digest or closure (for example older rollout state
      without stored provenance) skips the optional preflight and executes
      local rollback

  Scenario: activation, idempotency and health
    Given the closure is verified
    And the action is `switch` or `boot` and current closure already equals
      expected_closure
    Then activation is skipped as idempotent
    Otherwise the worker executes `exec.activate` with host, closure, action
      and verbose=false under `/run/nod/deploy.lock`
    And it verifies health through `exec.health`
    And `test`/`boot` actions follow their activation action
    And a rollback permit executes `exec.rollback` and health verification

  Scenario: daemon restart during permit activation replays safely
    Given a permit's activation or rollback restarting `nod-daemon` mid-execution
    When the new daemon starts before the pending permit was recorded terminal
    Then orphaned `InProgress` capability journal records are dropped on
      startup and the pending permit is replayed in sequence
    And the target activation/rollback durable record and deployment lock are
      consulted: a running unit is awaited, a completed consistent target is
      skipped/idempotent, and no second activation or generation is mixed
    And the permit completes from the true recorded result and health verdict
    And pushed `exec.activate` transport loss during the same restart is
      reconciled through `exec.status` kind activation instead of failing the
      activation while it actually succeeded

  Scenario: local policy, actor and audit
    Then every capability call uses the local capability handler with actor
      chain `node:<signer>` (plus tenant), plan_hash and authority_epoch
    And operation id `gitops-permit:<id>:<operation>` and distinct capability/
      store-pull idempotency keys are used
    And local policy/approval/capability/trust/deploy-lock enforcement applies
      as for pushed operations
    And activation/rollback results record a signed audit entry
      (`deploy`/`rollback`) with capability `gitops.pull` and permit detail

  Scenario: result recording and events
    Then each execution records permit id, sequence, action, epoch, plan hash,
      target host, expected closure, status succeeded|failed, terminal stage
      (authorization, policy, pull, activation, health, rollback or completed;
      successful activation/verification completes as completed and
      successful rollback records rollback), optional detail/health verdict,
      finish time and duration
    And `gitops_permit_executed` is emitted with ok/detail

  Scenario: target policy example
    Given a target policy with default deny
    Then a rule allowing the controller node actor `node:<controller-node-id>`
      for `store.pull`, `store_pull`, `exec.activate`, `deploy_apply`,
      `exec.rollback`, `rollback_apply`, `exec.health`, `exec.status` and
      `fleet_status` (plus `exec.probe` where reachability is checked) lets
      the pull worker execute
    And denying those capabilities fails the permit at stage `policy` with
      `policy.denied` before any activation
```

---

## Feature: Coordinator permit send, polling and rollback

```gherkin
@gitops @pull @coordinator @adr-079
Feature: The coordinator sends permits and observes target execution

  Scenario: planning and store sources
    Given a target whose `node.gitops.pull.enabled = true`
    Then the plan marks its execution kind `pull`
    When the coordinator prepares permit sources and expected closure digest
    Then a remote builder direct store source is first when the target trusts
      the builder in `[store.trust].trusted_nodes`
    And an executor pull-and-serve store source is an ordered fallback/addition
      when the target trusts the executor and the executor trusts the builder
    And a local build uses executor store sources
    And optional trusted earlier-wave store sources are appended
      deterministically when available
    And no permitted source fails typed before activation

  Scenario: signing, sending and acknowledgement
    Then the coordinator reserves a monotonic per-target permit sequence and
      persists it in rollout state
    And it signs a permit with plan hash, revision, action, expected closure,
      expected closure digest, store sources, authority epoch, sequence, target
      host, tenant/trust domain, fresh id/nonce and default 300 s validity
    And it persists the pending permit, emits `gitops_permit_sent` and sends
      it over `gitops-permit-v2`
    And an accepted/queued ack continues to polling
    And a rejected non-duplicate ack fails the host (typed code/message) and
      clears pending
    And `gitops.permit_duplicate` is treated as already queued so polling
      continues
    And a matching unexpired pending permit is reused on retry

  Scenario: status/health polling and completion
    Then the coordinator polls `exec.status {kind: "gitops_pull"}` every
      500 ms up to 120 s (default policy)
    And for `switch` it also polls `exec.status {kind: "current_closure"}`
    And it polls `exec.health`
    And the host succeeds only when the latest result for the permit id is
      succeeded, health is Healthy or DegradedPreExisting, and the current
      closure matches expected_closure for switch
    And a timeout fails the host with no silent success
    And test/boot/rollback do not wait for current closure

  Scenario: failure semantics and rollback
    Given a permit result fails at pull, policy or authorization
    Then the host fails without a rollback permit
    Given activation or health fails and auto-rollback is enabled
    Then the coordinator sends a signed rollback permit with the next sequence
      and same plan hash/revision/epoch, populated from stored host
      current_closure/current_closure_digest/current_store_sources provenance
    And older rollout state without provenance yields empty closure/sources and
      the target skips the optional preflight
    And it polls rollback execution/health
    And pre-activation failures never send rollback
    Given a pull target is offline/unreachable
    Then permit delivery fails the host without silent success
    And a later cycle retries with a newer authority epoch and monotonic
      sequence

  Scenario: unsupported targets/protocol
    Given a peer that does not negotiate `gitops-permit-v2` or a target with
      missing pull coordinator context
    Then the target fails with typed `capability.version_mismatch` /
      `gitops.pull_coordinator_missing` before side effects
    And push-configured targets continue through the existing capability route
```

---

## Feature: `pull_status` CLI/catalog/MCP and daemon visibility

```gherkin
@gitops @pull @status @adr-079
Feature: Pull state is observable locally and through daemon status

  Scenario: pull_status operation
    Then catalog operation `pull_status` has empty `{}` input and returns
      `PullPermitStatus { enabled, target_host, authority_epoch, last_sequence,
      pending[], latest_result, executed_count, updated_at }`
    And it is read-only, scope `none`, pure, `open_world: false`, MCP-exposed
      and available in MCP read-only mode
    And authorization uses capability `pull_status`
    And `nod sync pull-status [--node-config PATH] [--flake PATH] --json`
      returns the `pull_status` envelope; human output shows enabled/target/
      epoch/sequence/pending/last result/executed count
    And `nod sync status` includes optional local `pull` status and renders it

  Scenario: daemon status/metrics/events
    Given a target daemon with `[gitops.pull] enabled = true`
    Then `workers.pull` is true and `workers.gitops` may be false
    And `RuntimeSnapshot.pull` carries the private status and
      `processed_this_run`
    And JSON and Prometheus metrics count permits_sent, permits_accepted,
      permits_rejected, permits_executed and permits_failed
      (`nod_permits_*_total`)
    And `exec.status {kind: "gitops_pull"}` on the target returns the local
      pull status
    And events gitops_permit_sent/accepted/rejected/executed are journaled and
      can be followed

  Scenario: VM verification
    Given `vm-gitops-pull` with a controller CLI node and runtime-only target
      over direct Iroh
    Then offline permit delivery fails and persists a failed rollout
    And a target policy denying the signer fails at stage `policy` without
      activation
    And a later allowed run delta-pulls/verifies the store closure, activates
      under the deployment lock, verifies health and completes with newer
      epoch/sequence
    And persisted rollout and target pull-permit state and target daemon
      status reflect the results
    And cache/artifacts are disabled in the VM configs
```
