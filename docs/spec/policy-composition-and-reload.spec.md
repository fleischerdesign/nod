# nod — Policy Composition, Platform Layer and Atomic Reload Specification

> Gherkin feature specification for ADR-059
> (`../adr/059-system-policy-composition-and-reload.md`), extending ADR-051:
> system/local/platform `PolicySet` conjunction, principal patterns, approver
> precedence, signed platform layer and fail-closed reload. Scenarios are
> observable against the domain/governance functions, the file loader, the
> daemon runtime and the MCP server; no real Nix/network is required.

---

## Feature: Composite policy evaluation

```gherkin
@governance @policy @adr-059
Feature: System, local and platform policy documents compose strictly

  Scenario: all present documents must allow
    Given a system policy that allows `deploy_apply`
    And a local policy that denies `deploy_apply`
    When the request is evaluated
    Then the decision is Deny with `policy.denied`

  Scenario: a hard deny wins in document order with system first
    Given a system policy with a matching deny rule
    And a local policy with a matching allow rule
    When the request is evaluated
    Then the decision is Deny and the reason names the system rule

  Scenario: multiple closed windows use the latest next opening
    Given a system rule and a local rule both matching with closed windows
    When the request is evaluated outside both windows
    Then the decision is Deny with code `policy.window_closed`
    And `retry_at` is the latest next opening across the closed windows

  Scenario: constraints merge as tightenings
    Given one document requires a plan and sets max_hosts 4
    And another sets max_hosts 2 and requires a healthy canary
    When the request is allowed
    Then constraints require a plan
    And max_hosts is 2
    And canary hold is the maximum of both
    And require_canary_healthy is true if either requires it

  Scenario: defaults apply when no document rule matches
    Given no rule matches in a document
    When that document's default is allow
    Then it imposes no refusal
    And a document default of deny refuses the request
    And a document default of require_approval requires an approval

  Scenario: no policy loaded allows local requests
    Given no policy document is configured
    When a local catalog operation is authorized
    Then it is allowed with no plan or approval requirement
    And a peer/platform principal is still denied (explicit grant required)

  Scenario: approver patterns come from the highest-precedence document
    Given a system policy exists with approvers `["user:root"]`
    And a local policy lists `["user:alice"]`
    Then actor approvers are the system list
    And owner-local fallback uses the system list

  Scenario: remote/platform approvers use system or local+platform
    Given a system policy exists
    Then a platform principal is an approver only if it matches the system
      approvers
    Given no system policy exists
    Then a platform principal is an approver if it matches local or platform
      approvers
```

---

## Feature: Principal patterns and peer evaluation

```gherkin
@governance @principal @adr-059 @adr-068
Feature: Policy patterns cover local, agent, platform and node principals

  Scenario Outline: principal patterns validate and match
    Given a principal `<principal>`
    When pattern `<pattern>` is evaluated
    Then it matches `<matches>`

    Examples:
      | principal                       | pattern                | matches |
      | local user `alice`              | `user:alice`           | true    |
      | local user uid 1000             | `uid:1000`             | true    |
      | local user group `ops`          | `group:ops`            | true    |
      | local agent `ci`                | `agent:ci`             | true    |
      | platform tenant acme subject b  | `platform:acme/b`      | true    |
      | platform tenant acme subject b  | `platform:acme/*`      | true    |
      | platform tenant acme subject b  | `platform:*`           | true    |
      | platform with role operator     | `role:operator`        | true    |
      | node id N                       | `node:<hex N>`         | true    |
      | node id N                       | `node:*`               | true    |
      | local user                      | `node:*`               | false   |
      | node                            | `platform:*`           | false   |

  Scenario: malformed principal patterns are rejected
    For each of `user:`, `uid:x`, `platform:acme`, `node:abc`, `role:`
    When the pattern is validated
    Then it is invalid

  Scenario: peer access requires an explicit grant in every matching document
    Given a policy with matching allow rules in system and local
    When a node/platform principal is evaluated
    Then it is allowed
    Given one matching document defaults to deny
    When the node/platform principal is evaluated
    Then it is denied
    Given no document contains a matching allow/require-approval rule
    When a node/platform principal is evaluated
    Then it is denied even if defaults are allow
```

---

## Feature: Policy sources and signed platform layer

```gherkin
@governance @policy @platform @adr-059 @adr-068
Feature: Policy sources have explicit precedence and the platform layer is signed

  Scenario: system baseline path and local precedence
    Given the system policy file exists
    When the effective policy set is loaded
    Then the system document is read from `/etc/nod/policy.toml`
    And the local document comes from `--policy`/`NOD_POLICY` or
      `.nod.toml [defaults].policy`
    And CLI/env policy beats `.nod.toml` policy
    And a local path equal to or byte-identical with the system file is
      deduplicated

  Scenario: node config contributes only platform policy anchors
    Given node config `policy.trust_anchors`
    When policy sources are resolved
    Then those anchors verify signed platform policy layers
    And policy file paths come only from the fixed system path and the local
      CLI/config source

  Scenario: an invalid system policy fails closed
    Given a malformed or unsupported-version system policy file
    When the policy set is loaded
    Then the load fails with a config error naming the policy file

  Scenario Outline: signed platform layer validation
    Given a signed platform policy layer
    When it is verified
    Then `<condition>` fails with `<error>`

    Examples:
      | condition                        | error                |
      | signature does not verify        | InvalidSignature     |
      | signer is not a policy anchor    | UnknownAnchor        |
      | expired                          | Expired              |
      | issued too far in the future     | NotYetValid          |
      | tenant does not match node       | WrongTenant          |
      | trust domain does not match node | WrongTrustDomain     |
      | policy version is zero           | invalid input        |
      | expiry is before issue           | invalid input        |

  Scenario: platform policy updates require newer versions and fresh nonces
    Given a stored platform layer at version 2
    When an update with version 2 arrives
    Then it is rejected with `policy.stale_version`
    When an update with version 3 and a fresh nonce arrives
    Then it is verified, persisted at
      `<state-dir>/private/platform-policy.json` (0600) and audited as `policy`
    And a replayed nonce is rejected as `policy.replay`

  Scenario: stored platform policy fails closed when invalid or expired
    Given the stored platform layer is expired or signature-invalid
    When it is loaded at daemon startup or reload
    Then loading fails and the node does not use that layer
```

---

## Feature: Reload semantics

```gherkin
@governance @reload @adr-059
Feature: Policy reload is atomic and fail-closed

  Scenario: MCP reloads policy on each tool call
    Given an MCP server with a flake-root policy
    When the policy file changes to a valid deny
    Then the next tool call evaluates the new deny
    When the policy file becomes invalid
    Then the next tool call fails closed before the operation runs
    And an MCP policy in the flake root is honoured from a foreign cwd

  Scenario: daemon reload swaps the live policy slot only after success
    Given a running daemon enforcing policy v1
    When the system or local policy file changes to v2
    And a control `reload` or SIGHUP triggers reload
    Then the daemon evaluates v2 after the reload completes
    And `daemon_reloaded` is emitted with the provider count
    And the platform layer is recomposed and verified into the same swap

  Scenario: failed daemon reload keeps the last known-good policy
    Given a running daemon enforcing policy v1
    And the policy file becomes invalid
    When a reload is attempted
    Then `daemon_reload_failed` is emitted and logged
    And the daemon continues enforcing v1
    And a subsequent valid reload succeeds

  Scenario: unattended daemon activities defer under live policy
    Given the live policy denies, closes a window, or requires approval/plan
      for `sync_apply` or `integration_apply`
    When a sweep or provider run is due
    Then it does not start
    And `cycle_deferred` carries the reason and optional until/next open
    And the schedule reflects the deferral

  Scenario: policy deferral is visible and retryable
    Given a closed maintenance window
    Then `policy.window_closed` is retryable with `next_open` in details
    And the daemon reschedules to `next_open`
```
