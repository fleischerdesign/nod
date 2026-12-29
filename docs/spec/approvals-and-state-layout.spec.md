# nod — Daemon-Mediated Approvals and State Layout Specification

> Gherkin feature specification for ADR-060
> (`../adr/060-daemon-mediated-approvals-and-state-layout.md`): approval
> requests, single-use approvals, platform approval assertions, daemon-first
> control flow and the private/shared state layout. Scenarios are observable
> against the ApprovalService, file stores, daemon control socket and CLI; no
> real Nix/network is required.

---

## Feature: Approval creation and plan binding

```gherkin
@governance @approval @adr-060
Feature: Approvals are policy-authorized, capability/plan-bound and expiring

  Scenario: approval creation requires policy and an approver actor
    Given no policy is loaded
    When an approval is created
    Then it fails with `policy_required`
    Given a policy whose approvers match the actor
    When the approval is created
    Then it stores the actor, capability, plan hash, creation and expiry times
    Given an actor not matching the approver patterns
    Then creation fails with `not_approver`

  Scenario: TTL bounds
    Given no TTL supplied
    Then the default lifetime is 900 seconds
    Given a TTL of 1..=604800 seconds
    Then it is accepted
    Given a TTL of 0 or above 604800
    Then it fails with `invalid_ttl`

  Scenario: capability metadata decides plan binding
    Given `deploy_apply`, `sync_apply`, `sync_rollback` or `integration_apply`
    Then a non-empty plan hash is required (`plan_required` otherwise)
    Given `rollback_apply` or `integration_rollback`
    Then a supplied plan hash is rejected (`plan_unsupported`)
    Given an open/plugin operation id
    Then a plan hash is optional but blank is invalid
    Given an operation that does not accept approvals
    Then creation is refused with `unsupported_capability`

  Scenario: approval metadata is derived from the catalog
    Given a catalog operation with approval metadata
    When its approval policy is looked up
    Then the descriptor metadata applies
    And an unknown/open operation id gets optional plan binding
```

---

## Feature: Pending requests and cross-user flow

```gherkin
@governance @approval @request @adr-060
Feature: A requester can ask another approver and the approver acts by request id

  Scenario: a pending request is created
    Given an authenticated requester
    When `approval_request` is called with capability, optional plan hash,
      reason and TTL
    Then a pending request with a UUID is stored with the requester actor
    And its expiry is set
    And a blank reason is invalid
    And pending requests are bounded per actor (20) and per store (200)

  Scenario: an approver approves the request by id
    Given a pending request from requester R
    When approver A calls approve with the request id
    Then A must match the policy approvers
    And any supplied capability/plan hash must match the request
    And A must not share identity with R (`self_approval`)
    And the request is pending and unexpired otherwise `used`/`expired`
    And the request becomes `approved` and an approval with the same id is
      stored
    And approving an already-approved request fails with `used`

  Scenario: consumption validates and atomically marks the approval used
    Given an approval id, capability, plan hash and requester
    When the approval is consumed
    Then existence, unused state, expiry, capability, plan hash, approver
      policy and requester distinctness are checked in that order
    And success stores `used_at` and returns the approval
    And a second consumer gets `used`
    And two concurrent consumers yield exactly one success

  Scenario: plan verification happens before approval consumption
    Given a destructive request with a mismatched plan hash and a valid
      approval id
    Then the request fails with `plan.mismatch` (or `plan.required`)
    And the approval is not consumed

  Scenario: stable approval error reasons
    For each failure:
      not found -> `not_found`
      used -> `used`
      expired -> `expired`
      wrong capability -> `capability_mismatch`
      wrong plan -> `plan_mismatch`
      not an approver -> `not_approver`
      same identity -> `self_approval`
      unsupported -> `unsupported_capability`
      missing plan -> `plan_required`
      forbidden plan -> `plan_unsupported`
      bad ttl -> `invalid_ttl`
      pending limit -> `pending_limit`
      policy required -> `policy_required`
    Then the API error is `policy.approval_invalid` with
      `details.reason` set to the slug
```

---

## Feature: Platform-signed approval assertions

```gherkin
@governance @approval @platform @adr-060 @adr-068
Feature: Platform-signed approval assertions are verified and consumed once

  Scenario: an assertion verifies against anchors and scope
    Given an `ApprovalAssertion` with approval id, requester, approver,
      capability, plan hash, tenant, trust domain, issue/expiry, nonce and
      signer signature
    When it is verified
    Then signer must be a trust anchor
    And signature, time window, scope/capability/plan, tenant and trust domain
      must match
    And approver must be distinct from requester when requester is present

  Scenario: approver must match active policy
    Given a signed assertion whose approver does not match the active policy
      approver patterns
    Then it is rejected with `not_approver`

  Scenario: consumed assertions are persisted
    Given a valid assertion consumed once
    When it is presented again
    Then it fails with reason `used`
    And consumption is recorded in `<state-dir>/private/approvals.json`
      (`consumed_assertions`) and audited as `approval`
```

---

## Feature: Daemon-first control flow

```gherkin
@approval @daemon @adr-060
Feature: Approvals are managed and consumed through the daemon when available

  Scenario: daemon control methods support the full flow
    Given a running daemon
    When a client calls `approval.create`, `approval.request`, `approval.list`
      or `approval.consume`
    Then the daemon validates actor/approver/capability/plan scope and
      mutates the private store
    And mutating control methods are peer-authorized (approval.request)
    And approval administration is audited as `approval`

  Scenario: CLI uses the daemon first
    When `nod approve` or `nod approvals` runs with a daemon available
    Then it calls the daemon control method
    And `nod approve --request ID` approves a pending request
    And `--ttl` accepts `<n>s|m|h|d` and rejects invalid/zero values
    And `nod approvals` lists approvals and pending/approved requests

  Scenario: embedded fallback is limited to no-system-policy mode
    Given the daemon is unavailable
    And no mandatory system policy is loaded
    When `nod approve`/`nod approvals` runs then the embedded path uses the
      same `<state-dir>/private/approvals.json` layout (0600)
    Given a mandatory system policy is loaded
    When the daemon is unavailable
    Then the command fails closed with `daemon.unavailable`
```

---

## Feature: Private/shared state layout

```gherkin
@state @layout @adr-060
Feature: The state directory has one enforced private/shared layout

  Scenario: layout permissions are enforced
    Given a state directory
    When the layout is ensured
    Then `<state-dir>` has mode 0750
    And `<state-dir>/private` has mode 0700
    And `<state-dir>/shared` has mode 2770 (setgid; falls back to 0770 where
      setgid is forbidden)
    And private files are written 0600 via atomic temp+rename
    And shared files are written 0660 regardless of umask via atomic
      temp+rename

  Scenario: private state files live under private
    Then the layout holds node key, identity state, operation journal,
      approvals/requests/assertions, agent credentials, signed audit
      log/key/head/lock, authority state, platform policy,
      `pull-permits.json` (target pull-permit queue/result/history, schema v2)
      and builder `build/state.json` (schema v2)
    And `<state-dir>/audit.pub` is published at 0644

  Scenario: shared operational state lives under shared
    Then the layout holds `state.json` (schema v3, including bounded
      `verified_history`), `gitops-rollout.json` (persisted GitOps rollout
      state, schema v3, including host
      `current_closure_digest`/`current_store_sources` provenance and
      per-integration node states), `sync.lock` (GitOps writer),
      `runtime.lock` (daemon runtime), `events.jsonl` (rotated), `integrations/`
      (ownership, rollback plan, lock and `<name>.revisions.json` verified
      declaration history schema v1 bounded to 20; legacy `shared/providers/` migrated),
      `coordinator-state.json`, the generic opaque artifact cache (`artifacts/`),
      the core store-path distribution state under `store/` (`staging/` with
      `chunks/<scope>/<2 hex>/<blake3>`, `ops/` owner/pid/expiry/needs/touched
      records and `.lock`, `tmp/`, short-lived `tmp/`, pid-labeled temporary
      `leases/`, persistent `roots/`, `locks/` including `published.lock`,
      and `published.json`; cleanup is non-destructive by dead pid/TTL per
      `staging.ttl_secs` and `cleanup.*_ttl_secs`),
      the content-addressed build graph/blob store
      `build-artifacts/{graphs,blobs}`, build campaign documents/locks
      `build-campaigns/<campaign-id>.{json,lock}` (schema v2) and the default
      namespace cache under `cache/` (`chunks/`, shared `StorePathManifest`
      objects under `manifests/ns-<namespace>/...`, `variants/`,
      `metadata.redb` schema v2, ephemeral `stage/`, optional `peer-cache/`,
      `keys/`, `gc-roots/`, `tier0-gc-root-leases/`, scratch `tmp/` and
      `staging/`; with S3 storage the immutable objects live in the bucket and
      local state keeps index/staging/temp/keys)

  Scenario: legacy layouts are rejected
    Given any of state.json, sync.lock, events.jsonl, approvals.json,
      approvals.lock, providers/, shared/approvals.json or
      shared/approvals.lock exists at the state root
    When the state layout is prepared
    Then state preparation fails closed naming the legacy path
    And no legacy shared approval file or migration is used
```
