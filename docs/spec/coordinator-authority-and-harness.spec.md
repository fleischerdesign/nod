# nod — Authority, Leases, Coordinator Worker, Harness and Self-Hosted Boundary Specification

> Gherkin feature specification for ADR-068 and ADR-069
> (`../adr/068-remote-trust-platform-policy-approvals-and-authority.md`,
> `../adr/069-coordinator-worker-and-self-hosted-boundary.md`): desired-state
> authority/leases, coordinator worker registry/presence/queue/leases/audit,
> persisted observation, in-repo harness and self-hosted/no-SaaS boundary.
> Scenarios are observable against domain state machines, worker tests,
> catalog operations and VM harness; no real SaaS or public network is needed.

---

## Feature: Desired-state authority and leases

```gherkin
@authority @lease @adr-068
Feature: One authority per host with fencing epochs and leases

  Scenario: desired-state updates are monotonic and authority-bound
    Given an authority state bound to a tenant/trust domain
    When a verified desired-state update arrives with version/epoch
    Then versions and epochs must be greater than zero
    And tenant/trust domain must match
    And a stale epoch fails `authority.stale_epoch`
    And a stale version at the same epoch fails `authority.stale_version`
    And a new version records revision/digest/signer/time and updates the
      epoch when higher
    And a higher epoch clears an older-epoch lease

  Scenario: leases serialize authority holders
    Given an active lease held by node A at epoch E
    When node B tries to acquire/renew another lease at epoch E
    Then it fails `authority.lease_conflict`
    When the lease expires
    Then node B can acquire a lease
    And a renewal of the same lease/holder must not shorten expiry
    And revoking a lease is epoch-checked and removes it
    And stale/unknown lease operations fail typed

  Scenario: authority signer configuration
    Given `authority.kind`
    Then `coordinator` accepts only the configured coordinator node id
    And `platform` accepts a trust anchor of the configured tenant
    And `local_gitops` accepts a trust anchor
    And with no authority configured a trust anchor signer is required
    And tenant/domain mismatches are refused
```

---

## Feature: Coordinator worker registry and presence

```gherkin
@coordinator @worker @adr-069
Feature: The worker tracks node presence and capabilities with tenant binding

  Scenario: register and refresh nodes
    Given a coordinator worker bound to a tenant/trust domain
    When a node registration is added
    Then name/endpoint must be non-empty and tenant/domain must match
    And the node record is persisted in the snapshot when configured
    When `refresh_node` connects to the peer
    Then it reads the descriptor, checks node id equals the registered node
      id and tenant/domain binding
    And on success updates capabilities/labels/tags/roles/online/last_seen
    And on failure marks the node offline with the error and returns the error

  Scenario: heartbeat and presence sequences
    Then a heartbeat with sequence <= last sequence is rejected as conflict
    And a valid heartbeat marks online and records last seen
    And presence updates require matching binding and can mark offline
    And nodes stale beyond the heartbeat timeout are marked offline with
      `presence timeout`

  Scenario: desired-state offline queue
    Given a registered node
    When desired state is enqueued with revision/epoch
    Then a signed update is created with incremented version, fresh nonce,
      digest and expiry; an epoch older than the highest queued epoch fails
      `authority.stale_epoch`
    And entries are pending; delivery only attempts online due entries and
      retains entries while offline
    And a matching ack marks acked and updates last desired version/applied
      revision
    And missing/mismatched acks increment attempts and schedule retry with
      backoff; permanent errors or max attempts mark failed
    And transport errors mark the node offline and retain the entry

  Scenario: lease tracking
    Then renew/revoke requests record tracked lease records with states
      active/expired/revoked/conflict/stale_epoch/offline/failed and errors

  Scenario: cache availability hints
    Then the worker records TTL-bound `cache_availability` hints only for
      online registered nodes with valid tenant/trust binding, clamps TTL to
      3600 s, bounds the table and purges hints on offline/revocation/expiry
    And snapshots expose `cache_availability`; hints are advisory and never
      grant access (ADR-073, cache-peer-serving-and-tiers.spec.md)
```

---

## Feature: Coordinator observation and snapshot

```gherkin
@coordinator @observation @adr-069
Feature: Coordinator state is observable through read-only operations and CLI

  Scenario: snapshot persistence
    Then `CoordinatorSnapshot` version 1 carries coordinator node id,
      tenant/trust domain, generated_at, nodes, queue, leases and audit summary
    And `FileCoordinatorSnapshotStore` writes
      `<state-dir>/shared/coordinator-state.json` with mode 0660 atomically

  Scenario: read-only catalog operations
    Then `coordinator_status`, `coordinator_nodes`, `coordinator_queue` and
      `coordinator_leases` are read-only catalog operations (MCP-exposed,
      open_world false)
    And nodes filter by tenant and online state
    And queue filters by node id and state pending|acked|failed
    And leases filter by node id and state active|expired|revoked|conflict|
      stale_epoch|offline|failed
    And invalid ids/states are invalid input

  Scenario: CLI observation
    When `nod coordinator status|nodes|queue|leases [--state-dir PATH]` runs
    Then it reads the snapshot (default NOD_STATE_DIR/configured state root)
    And emits the standard envelope with `--json`
    And human output lists the matching nodes/queue/leases/status summary
```

---

## Feature: Audit collection and harness

```gherkin
@coordinator @audit @harness @adr-069
Feature: The worker collects signed audit batches and a test harness proves topologies

  Scenario: audit collection uses the forwarding service
    Given a worker with an audit collector
    When a signed contiguous AuditForward batch arrives from a peer
    Then it verifies signatures/sequences, accepts and summarizes batches/
      records/last sequence per node/error in the snapshot
    And gaps/corruption are rejected

  Scenario: in-repo harness is test infrastructure only
    Then the harness can start test nodes and a minimal coordinator/gateway
      over Iroh direct or TLS fallback
    And `nod-test-harness coordinate|tls` is an internal helper, not a
      product CLI command or production gateway
    And integration tests cover presence/desired-state/lease/conflict/
      revocation/default-deny/tenant isolation/audit and customer-gateway
      `coordinate.apply`
    And VM checks use the harness against a real target daemon
```

---

## Feature: Self-hosted parity and no-SaaS boundary

```gherkin
@selfhosted @boundary @adr-069
Feature: Self-hosted nod works without SaaS and the SaaS product stays out of core

  Scenario: self-hosted operation
    Then a single `nod` binary provides CLI, MCP, daemon, coordinator
      observation and capability presets
    And local/Iroh direct or self-hosted relay operation works with no
      license gate, phone-home or mandatory SaaS connection
    And local policy/approvals/audit/authority and local capabilities work
      offline
    And the single-writer embedded fallback is guarded against running
      concurrently with a daemon

  Scenario: open-core boundary and deferred SaaS
    Then no multi-tenant SaaS API/UI/OIDC/SSO/SCIM/RBAC/billing/quotas,
      hosted gateway/relay service, hosted artifact/build service, secret
      vault, policy-signing service or tenant database is implemented in nod
    And per-tenant quotas/rate limits, hosted gateways/services and
      production TLS gateway deployment are deferred to a separate future
      service consuming the generic ports/worker library
    And documentation does not present future SaaS features or explicitly
      deferred cache limits as shipped (I10 cache scope and deferrals are
      recorded in ADR-072–074 and docs/architecture/cache-positioning.md)
```
