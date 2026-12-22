# nod — Governance Policy, Approvals and Actor Audit Specification

> Gherkin feature specification for ADR-051
> (`../adr/051-governance-policy-approvals-and-actor-audit.md`): policy
> documents, actor identity, operation authorization, plan binding, single-use
> approvals, audit v3 and daemon policy deferral. Scenarios are observable
> against the operation functions, the approval file store and mock adapters;
> no real Nix/SSH/network is required.

---

## Feature: Policy documents and evaluation

```gherkin
@governance @policy @adr-051
Feature: A TOML policy document controls who may invoke which capability on which hosts

  Scenario: a policy document is parsed and validated
    Given a policy with version 1, default allow, approvers and ordered rules
    When the policy is loaded
    Then it parses and validates
    And unknown fields are rejected
    And an unsupported version is rejected

  Scenario: an absent policy allows every request
    Given no policy file is configured
    When any catalog operation is authorized
    Then the permit has no plan requirement and no approval requirement

  Scenario: first matching rule wins and the default applies otherwise
    Given rules in file order
    When a request matches the first matching rule
    Then that rule's effect and constraints apply
    And a request matching no rule uses the document default

  Scenario: actor patterns match user, uid and group
    Given an actor with uid, user and groups
    Then `*` matches
    And `user:<name>` matches the login name
    And `uid:<n>` matches the numeric uid
    And `group:<name>` matches a group
    And malformed or unknown patterns never match

  Scenario: capability patterns are globs
    Given a rule with capability `deploy_*`
    When capability `deploy_apply` is evaluated
    Then the rule matches
    And capability `fleet_status` does not match it

  Scenario: a scope rule requires every host to match every specified dimension
    Given a rule scoped by host glob, tag and role
    When every resolved host matches all specified dimensions
    Then the rule matches
    And when one host fails a dimension the rule does not match
    And a restricted scope never matches an empty host set
    And an unrestricted scope matches an empty host set

  Scenario: max_hosts is enforced
    Given a matching rule with max_hosts 2
    When a request resolves 3 hosts
    Then the decision is Deny with code `policy.max_hosts`

  Scenario: maintenance windows evaluate timezone and next opening
    Given a rule with a same-day window in an IANA timezone
    When the request time is inside the window
    Then the rule allows the request
    And when the request time is outside every window
    Then the decision is Deny with code `policy.window_closed`
    And `retry_at` is the earliest next window opening

  Scenario: invalid windows are rejected at load
    Given a window with end not after start, an unknown timezone or no days
    When the policy is validated
    Then loading fails with a configuration error

  Scenario: policy path precedence
    Given a global `--policy PATH` flag or `NOD_POLICY`
    Then it wins over `.nod.toml` `[defaults].policy`
    And a relative `[defaults].policy` resolves against the config file directory
    And with neither configured no policy is loaded
```

---

## Feature: Operation authorization

```gherkin
@governance @authorize @adr-051
Feature: Every catalog operation is authorized before it acts

  Scenario: every catalog operation evaluates policy
    Given a loaded policy
    When any catalog operation runs
    Then it evaluates policy with its capability id and resolved hosts
    And it does so before any build or mutation

  Scenario: hostless operations evaluate with an empty host list
    Given a policy with a host-scoped rule
    When a daemon, provider or audit operation runs
    Then policy is evaluated with no hosts
    And the host-scoped rule does not match

  Scenario Outline: policy refusals map to refused exit 3
    Given a policy decision `<decision>`
    When the operation returns an error
    Then the error kind is `refused`
    And the code is `<code>`
    And the exit code is 3
    And retryable is `<retryable>`

    Examples:
      | decision                         | code                       | retryable |
      | deny                             | policy.denied              | false     |
      | closed window                    | policy.window_closed       | true      |
      | max_hosts exceeded               | policy.max_hosts           | false     |
      | approval required but missing    | policy.approval_required   | false     |
      | approval invalid                 | policy.approval_invalid    | false     |
      | plan required but missing        | plan.required              | false     |
      | plan hash mismatch               | plan.mismatch              | false     |
      | rollback requires a plan         | plan.unsupported           | false     |

  Scenario: a closed window carries next_open in details
    Given a request outside a maintenance window
    When the operation fails
    Then `error.details.next_open` is an RFC 3339 UTC timestamp
    And human output includes the next_open value

  Scenario: an invalid approval carries a reason slug
    Given an approval failure with reason `self_approval`
    When the operation fails
    Then `error.code` is `policy.approval_invalid`
    And `error.details.reason` is `self_approval`
```

---

## Feature: Plan binding

```gherkin
@governance @plan @adr-051
Feature: Destructive operations can be bound to the reviewed plan digest

  Scenario: plan hashes are deterministic SHA-256 digests
    Given the same logical plan with hosts in a different order
    When the plan hash is computed
    Then both hashes are equal
    And the hash starts with `sha256:` and has 64 hex digits

  Scenario: changing a plan changes its hash
    Given a deploy, sync or provider plan digest
    When a closure, option, attribute or destructive flag changes
    Then the hash changes

  Scenario: fleet_plan returns the deploy plan hash
    When `fleet_plan` runs
    Then its output includes `plan_hash`
    And `deploy_apply` recomputes the same plan and verifies a supplied hash

  Scenario: sync_plan returns the sync plan hash
    When `sync_plan` runs
    Then its report includes `plan_hash`
    And `sync_apply` recomputes it after fetch and drift evaluation
    And verifies a supplied hash before activation

  Scenario: provider_plan returns the provider plan hash
    When `provider_plan` runs
    Then its output includes `plan_hash`
    And `provider_apply` computes the digest from observe and plan before any write
    And verifies a supplied hash before writing

  Scenario: missing required plan is refused
    Given a policy with require_plan
    When a destructive operation omits plan_hash
    Then it fails with `plan.required` and no mutation

  Scenario: a mismatched plan is refused before mutation
    Given a policy or caller supplies a plan_hash
    When the freshly computed digest differs
    Then it fails with `plan.mismatch`
    And no deployment, activation or provider write occurs

  Scenario: rollback cannot be bound to a plan hash
    Given a policy with require_plan
    When `rollback_apply` runs
    Then it fails with `plan.unsupported`
    And rollback accepts an approval_id but no plan_hash
```

---

## Feature: Approvals

```gherkin
@governance @approval @adr-051
Feature: Approvals are single-use, bound to a capability and plan, and distinct from the requester

  Scenario: nod approve creates an approval
    Given a loaded policy whose approvers match the current actor
    When `nod approve --capability deploy_apply --plan-hash sha256:... --ttl 15m` runs
    Then an approval with a UUID is stored in the state directory
    And its capability, plan hash, creator, creation time and expiry are recorded
    And JSON output is an envelope with operation `approve`

  Scenario: approve requires a policy and an approver match
    Given no policy is loaded
    When `nod approve` runs
    Then it fails with `policy.denied`
    Given an actor not matching the policy approvers
    Then it fails with `policy.approval_invalid` and reason `not_approver`

  Scenario: approve requires a plan hash except for rollback
    When `nod approve --capability deploy_apply` omits `--plan-hash`
    Then it fails with `plan.required`
    When `nod approve --capability rollback_apply --plan-hash sha256:...` runs
    Then it fails with `plan.unsupported`
    When `nod approve --capability rollback_apply` omits the plan hash
    Then the approval is stored with no plan hash

  Scenario Outline: approval validation rejects invalid approvals
    Given an approval and a check that fails because `<reason>`
    When the approval is consumed
    Then the reason slug is `<slug>`

    Examples:
      | reason                         | slug                 |
      | the id does not exist          | not_found            |
      | it was already used            | used                 |
      | it is expired                  | expired              |
      | capability differs             | capability_mismatch  |
      | plan hash differs              | plan_mismatch        |
      | creator is not a policy approver | not_approver       |
      | creator is the requester       | self_approval        |

  Scenario: plan verification happens before approval consumption
    Given a destructive request with both a bad plan hash and an approval id
    When enforcement runs
    Then the request fails with `plan.mismatch`
    And the approval is not consumed

  Scenario: approval consumption is atomic
    Given two concurrent operations try to consume one approval
    When both call the file store
    Then exactly one succeeds
    And the other sees `used`

  Scenario: approvals are stored in the shared state directory
    Given a state directory (or `NOD_STATE_DIR`, default `/var/lib/nod`)
    When an approval is created
    Then `<state-dir>/approvals.json` has version 1 and the approval
    And consumption holds `<state-dir>/approvals.lock` across read/validate/claim/write

  Scenario: nod approvals lists stored approvals
    When `nod approvals --state-dir PATH --json` runs
    Then stdout is an envelope with operation `approvals` and the stored approvals
```

---

## Feature: Audit v3

```gherkin
@governance @audit @adr-051
Feature: Audit entries record the authenticated actor and run id

  Scenario: an audit entry carries actor and run_id
    Given a recorded operation
    When the audit entry is serialized
    Then it has `at`, `host`, `operation`, `outcome`
    And it has optional `revision`, `duration_ms`, `detail`
    And it has optional `actor` with uid, user and groups
    And it has optional `run_id`

  Scenario: the audit store is version 3 and reads version 2
    Given an audit file with version 3
    When the store reads it
    Then entries round-trip unchanged
    Given an audit file with version 2
    Then it remains readable and new fields default to null
    Given an audit file with version 1
    Then it is rejected as unsupported

  Scenario: nod audit renders actor and run
    Given an audit entry with actor `alice` (uid 1000) and run id `run-123`
    When human `nod audit` output is rendered
    Then it shows the actor and the run id
```

---

## Feature: Daemon policy deferral

```gherkin
@governance @daemon @adr-051
Feature: Unattended daemon activities defer when policy forbids them

  Scenario: a denied sweep does not start
    Given a daemon with a policy denying `sync_apply`
    When a sweep is due
    Then no sweep starts
    And `cycle_deferred` is emitted with the policy reason and an `until` timestamp
    And the next sweep is scheduled after the deferral

  Scenario: a closed window defers to next_open
    Given a policy whose `sync_apply` window is closed
    When a sweep is due
    Then `cycle_deferred` carries the window reason
    And `until` is the window's next opening time
    And the snapshot's `next_sweep_at` reflects the deferral

  Scenario: provider runs defer under provider_apply policy
    Given a due provider and a policy that denies or closes `provider_apply`
    When the provider is due
    Then the run is deferred
    And `cycle_deferred` is emitted
    And the provider's next run reflects the deferral

  Scenario: approval and plan requirements are unattended deferrals
    Given a daemon rule with effect require_approval or require_plan
    When a sweep or provider run is due
    Then it does not start
    And `cycle_deferred` names the policy/plan requirement
```

---

## Feature: Configuration surface

```gherkin
@governance @config @adr-051
Feature: Policy and state paths are configurable

  Scenario: global policy flag and environment
    Given `--policy PATH` or `NOD_POLICY`
    When a CLI or MCP process starts
    Then the policy is loaded once and bound to every operation

  Scenario: daemon policy via module
    Given `options.nod.daemon.policyFile = "/etc/nod/policy.toml"`
    When the module renders `nod-daemon`
    Then `ExecStart` contains `--policy /etc/nod/policy.toml`

  Scenario: approvals state directory
    Given `NOD_STATE_DIR` is set
    Then the approval store and CLI default use that directory
    And otherwise `/var/lib/nod` is used
```
