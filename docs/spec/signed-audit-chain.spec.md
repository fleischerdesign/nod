# nod — Signed Audit Chain, Verification and Forwarding Specification

> Gherkin feature specification for ADR-061 and ADR-068
> (`../adr/061-signed-audit-chain-and-verification.md`,
> `../adr/068-remote-trust-platform-policy-approvals-and-authority.md`):
> tamper-evident daemon audit log, Ed25519 signing, head anchor, `nod audit
> --verify`, signed audit forwarding and offline buffering. Scenarios are
> observable against the audit service/store, protocol forwarder and CLI; no
> real Nix/network is required.

---

## Feature: Signed audit entries

```gherkin
@audit @signed @adr-061
Feature: Audit entries are hash-chained and Ed25519-signed

  Scenario: an audit entry carries the v5 fields
    Given an operation outcome
    When it is recorded
    Then it has `at` (RFC 3339 UTC), `host`, `operation`, `outcome`
    And optional `revision`, `duration_ms`, `detail`, `actor`, `actor_chain`,
      `correlation_id`, `executor`, `capability`, `plan_hash`, `approval_id`,
      `run_id`
    And signed fields `version` (5), `seq`, `prev_hash`, `hash`, `signature`,
      `key_id`

  Scenario: audit operation ids are open but validated
    Then typed constructors cover core operations such as deploy, rollback,
      sync, provider, reconcile, agent, approval, store, cli, command, policy,
      identity, authority and audit
    And arbitrary plugin/capability operation ids are accepted when trimmed,
      non-empty, <=128 characters and free of whitespace/control characters

  Scenario: canonical hash and signature chain
    Given the first entry has seq 1 and the genesis prev_hash of 64 zeros
    When the entry is appended
    Then `hash` is SHA-256 of the canonical JSON of the signed fields
      (excluding hash and signature)
    And `signature` is Ed25519 over the hash bytes
    And `key_id` is the SHA-256 hex of the public key
    And the next entry's `prev_hash` equals this entry's `hash` and seq
      increments by one

  Scenario: audit signing key and public verification key
    Given a new state directory
    When the audit store opens
    Then `<state-dir>/private/audit.key` exists with mode 0600
    And `<state-dir>/audit.pub` exists with mode 0644 and version 1,
      algorithm `ed25519`, key_id and hex public key
    And the audit log is `<state-dir>/private/audit.jsonl` (0600)
    And the head anchor is `<state-dir>/private/audit.head` (0600)

  Scenario: daemon assigns timestamp/actor and bounds input
    Given a daemon audit record completes or fails
    Then the daemon sets the timestamp and authenticated actor
    And clears any client-supplied signed fields before signing
    And text fields over 4096 bytes are rejected
    And control rate limiting rejects more than 100 records/second with
      `rate_limited`
    And each signed entry is enqueued to the forwarding service when configured
```

---

## Feature: Verification

```gherkin
@audit @verify @adr-061
Feature: The audit chain and head anchor detect tampering and truncation

  Scenario: a valid log verifies
    Given a signed log with N intact entries and matching head
    When the log is verified
    Then result is `valid: true`, `entries: N` and no invalid entry

  Scenario Outline: tampering is detected with stable reasons
    Given an audit log with `<tamper>`
    When verification runs
    Then `valid` is false and the first invalid reason is `<reason>`

    Examples:
      | tamper                          | reason                  |
      | corrupt JSON line               | corrupt_entry           |
      | entry missing signed fields     | missing_signed_fields   |
      | unsupported version             | unsupported_version     |
      | duplicate or reordered seq      | reordered_or_duplicate  |
      | sequence gap                    | sequence_gap            |
      | previous hash mismatch          | prev_hash_mismatch      |
      | key_id differs from stored key  | key_id_mismatch         |
      | recomputed hash differs         | hash_mismatch           |
      | signature does not verify       | signature_invalid       |
      | head anchor invalid             | head_invalid            |
      | log truncated after head exists | truncated               |
      | head differs from last entry    | head_mismatch           |
      | entries exist but head missing  | missing_head            |

  Scenario: nod audit --verify requires the daemon
    When `nod audit --verify` runs with a running daemon
    Then it calls `audit.verify` and emits an envelope with operation
      `audit_verify` and the verify result
    And human output reports valid/invalid and the first invalid index, seq
      and reason
    Given no daemon is available
    Then it fails with `audit.unavailable`
```

---

## Feature: Reading audit history and CLI-only audit

```gherkin
@audit @cli @adr-061
Feature: Audit history is daemon-first with a limited private fallback

  Scenario: signed log lists newest-first with host/limit filters
    When `audit_list` reads the audit history
    Then entries are returned newest-first
    And an optional host filters by host
    And an optional limit caps the returned entries
    And a missing log reads as empty

  Scenario: embedded fallback uses the same private layout
    Given no daemon and no mandatory system policy
    When the CLI records/reads audit
    Then it uses `<state-dir>/private/audit.jsonl` and the same signing key
    Given a mandatory system policy and no daemon
    Then the daemon-first audit store fails closed with `audit.unavailable`

  Scenario: mutating CLI-only commands are audited
    Given a mutating CLI-only command such as `nod build` runs
    When the daemon audit store is active
    Then an audit entry with operation `cli`, actor, outcome and detail naming
      the capability id and effect class is recorded
    And a read-only CLI-only command records no audit entry
    And with a system policy an audit write failure fails the command
    And without one the failure is logged as a warning
```

---

## Feature: Signed audit forwarding

```gherkin
@audit @forwarding @adr-061 @adr-068
Feature: Nodes buffer and forward signed audit records with acknowledged batches

  Scenario: local entries are signed and buffered in a bounded outbox
    Given an `AuditForwardService` with the node keypair and capacity
    When a local audit entry is enqueued
    Then it is signed as a `SignedAuditRecord {node_id, sequence, entry,
      signature}` with a monotonic sequence
    And the outbox is bounded and drops/refuses beyond capacity

  Scenario: batches are contiguous and verified by the receiver
    When `next_batch(max_records)` builds a batch
    Then records are contiguous from `from_sequence` to `to_sequence`
    And `accept_forward` verifies every record signature, peer id, sequence
      contiguity and payload validity
    And a gap, corruption, invalid signature or wrong peer fails with
      `audit.forward_invalid`
    And duplicate/older accepted sequences return an idempotent ack
    And a valid batch returns `AuditAck {accepted: true}` and records the
      highest sequence per node

  Scenario: acknowledgement removes records and rejection retries
    When the sender receives an accepted ack for a batch
    Then the acknowledged records are removed from the outbox
    When the receiver rejects a batch
    Then the sender reports `audit.forward_rejected` and retains the batch

  Scenario: forwarding configuration and background loop
    Given node config `[audit.forward]`
    Then `peer` selects a configured `[peers.<name>]` with an Iroh endpoint
      and unset disables forwarding
    And defaults are interval 5 s, max_records 64 (1..=1024),
      retry_backoff_secs 5 and max_backoff_secs 300 (>= initial)
    And a configured peer requires `transport.iroh.enabled`, a node keypair
      and an Iroh transport at daemon startup
    When the daemon runs forwarding
    Then it retries the same pending batch, uses bounded exponential backoff,
      buffers while the peer is offline and drains one final flush on shutdown
    And the NixOS module exposes the same options under `nod.node.audit.forward`

  Scenario: protocol enforcement and audit administration
    Given the node protocol receives an `AuditForward` message
    Then the receiver verifies signatures/sequences and replies `AuditAck`
    And if forwarding is not configured it replies `accepted: false` with
      `audit.forward_unavailable`
    And identity/policy/authority administrative changes are audited with
      principal attribution
```
