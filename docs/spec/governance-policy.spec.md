# nod — Governance Policy, Approvals and Actor Audit Specification

> Gherkin feature specification for ADR-051
> (`../adr/051-governance-policy-approvals-and-actor-audit.md`), refined by
> ADR-058 (`agent:` actors), ADR-059 (system/local/platform policy composition
> and atomic reload), ADR-060 (daemon-mediated approvals and state layout) and
> ADR-061 (signed audit chain). Scenarios are observable against the policy
> evaluation functions, approval service/store, audit store and daemon/MCP
> governance wrappers; no real Nix/network is required. Detailed scenarios for
> the refinements live in `policy-composition-and-reload.spec.md`,
> `approvals-and-state-layout.spec.md`, `agent-credentials-and-auth.spec.md`
> and `signed-audit-chain.spec.md`.

---

## Feature: Policy documents and evaluation

```gherkin
@governance @policy @adr-051 @adr-059
Feature: A TOML policy document controls who may invoke which capability on which hosts

  Scenario: a policy document is parsed and validated
    Given a policy with version 1, default allow/deny/require_approval,
      approvers and ordered rules
    When the policy is loaded
    Then it parses and validates
    And unknown fields are rejected
    And an unsupported version is rejected
    And empty/duplicate rule ids, empty actors/capabilities or invalid actor,
      approver or window definitions fail at load

  Scenario: an absent policy allows local requests but denies remote peers
    Given no policy file is configured
    When a local catalog operation is authorized
    Then the permit has no plan requirement and no approval requirement
    And a platform, peer or node principal is denied with an explicit-grant
      requirement

  Scenario: first matching rule wins and the default applies otherwise
    Given rules in file order
    When a request matches the first matching rule
    Then that rule's effect and constraints apply
    And a request matching no rule uses the document default

  Scenario: actor patterns match user, uid, group and agent
    Given an actor with uid, user, groups and optional agent
    Then `*` matches
    And `user:<name>` matches the login name
    And `uid:<n>` matches the numeric uid
    And `group:<name>` matches a group
    And `agent:<name>`/`agent:*` match the resolved agent identity (ADR-058)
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
    And roles are open case-insensitive labels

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

  Scenario: policy path precedence and system baseline
    Given a global `--policy PATH` flag or `NOD_POLICY`
    Then it wins over `.nod.toml` `[defaults].policy`
    And a relative `[defaults].policy` resolves against the config file
      directory
    And with neither configured no local policy is loaded
    And when `/etc/nod/policy.toml` exists it is always composed as the
      mandatory system layer (ADR-059)
    And a byte-identical local/system file is deduplicated

  Scenario: composite strict conjunction
    Given system, local and signed platform policy documents
    When a request is evaluated
    Then every present matching document must allow
    And a hard deny wins in document order (system first)
    And closed windows across documents use the latest next_open
    And constraints combine as tightenings (plan OR, max_hosts min,
      canary hold max, healthy canary OR)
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
      | stale platform policy or version | `policy.platform_invalid`/`policy.platform_expired`/`policy.stale_version` | false |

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

  Scenario: remote/platform policy requires explicit peer grants
    Given a node or platform principal
    Then policy default effects never grant peer access
    And at least one matching document must have an explicit matching
      allow/require-approval rule and every matching document must permit it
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
    Given a deploy, sync or integration plan digest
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

  Scenario: integration_plan returns the integration plan hash
    When `integration_plan` runs
    Then its output includes `plan_hash`
    And `integration_apply` computes the digest from observe and plan before any
      write
    And verifies a supplied hash before writing

  Scenario: integration_rollback cannot be bound to a plan hash
    Then `integration_rollback` accepts an approval_id but no plan hash
    And a plan hash is refused as `plan.unsupported`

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
@governance @approval @adr-051 @adr-060
Feature: Approvals are daemon-mediated, single-use, bound to capability/plan and distinct from requester

  Scenario: nod approve creates an approval or approves a pending request
    Given a loaded policy whose approvers match the current actor
    When `nod approve --capability deploy_apply --plan-hash sha256:... --ttl 15m` runs
    Then an approval with a UUID is created through the daemon (or embedded
      private fallback only without a mandatory system policy)
    And its capability, plan hash, creator, creation time and expiry are
      recorded
    And `--request ID` approves a pending request by id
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
      | capability does not accept approvals | unsupported_capability |
      | TTL outside 1..=604800          | invalid_ttl          |
      | too many pending requests      | pending_limit        |

  Scenario: pending request flow
    Given a requester creates a request with capability, optional plan hash,
      reason and TTL (`approval_request`)
    Then a request id/UUID is stored as pending
    When an approver approves it by id
    Then approver policy, capability/plan match, pending/unexpired state and
      distinct identity are checked
    And an approval with the same id is stored and the request is approved

  Scenario: plan verification happens before approval consumption
    Given a destructive request with both a bad plan hash and an approval id
    When enforcement runs
    Then the request fails with `plan.mismatch`
    And the approval is not consumed

  Scenario: approval consumption is atomic
    Given two concurrent operations try to consume one approval
    When both call the approval store
    Then exactly one succeeds
    And the other sees `used`

  Scenario: approvals are stored in the daemon-private state directory
    Given a state directory (or `NOD_STATE_DIR`, default `/var/lib/nod`)
    When an approval is created
    Then `<state-dir>/private/approvals.json` has version 3 and mode 0600
      with private directory mode 0700
    And the document holds approvals, pending requests and consumed assertions
    And no shared-file `<state-dir>/approvals.json` or `approvals.lock` is used

  Scenario: nod approvals lists stored approvals and requests
    When `nod approvals --state-dir PATH --json` runs
    Then stdout is an envelope with operation `approvals`, approvals and
      pending/approved requests
```

---

## Feature: Signed audit v5

```gherkin
@governance @audit @adr-051 @adr-061
Feature: Audit entries identify the actor, run and integrity chain

  Scenario: an audit entry carries actor, run and signed v5 context
    Given a recorded operation
    When the audit entry is serialized
    Then it has `at`, `host`, `operation`, `outcome`
    And it has optional `revision`, `duration_ms`, `detail`
    And it has optional `actor` with uid, user, groups and optional agent
    And it has optional `actor_chain`, `correlation_id`, `executor`,
      `capability`, `plan_hash`, `approval_id` and `run_id`
    And daemon-signed entries add `version` 5, `seq`, `prev_hash`, `hash`,
      `signature` and `key_id`

  Scenario: the audit log is a signed private chain
    Then entries are appended to `<state-dir>/private/audit.jsonl` (0600)
      and Ed25519-signed with `<state-dir>/private/audit.key`
    And `<state-dir>/audit.pub` is published (0644)
    And `nod audit --verify` verifies chain, signatures and head anchor
    And legacy per-user JSON history files are not used

  Scenario: nod audit renders actor and run
    Given an audit entry with actor `alice` (uid 1000) and run id `run-123`
    When human `nod audit` output is rendered
    Then it shows the actor and the run id
```

---

## Feature: Daemon policy deferral

```gherkin
@governance @daemon @adr-051 @adr-059
Feature: Unattended daemon activities defer when policy forbids them

  Scenario: a denied sweep does not start
    Given a daemon with a policy denying `sync_apply`
    When a sweep is due
    Then no sweep starts
    And `cycle_deferred` is emitted with the policy reason and an `until`
      timestamp
    And the next sweep is scheduled after the deferral

  Scenario: a closed window defers to next_open
    Given a policy whose `sync_apply` window is closed
    When a sweep is due
    Then `cycle_deferred` carries the window reason
    And `until` is the window's next opening time
    And the snapshot's `next_sweep_at` reflects the deferral

  Scenario: integration runs defer under integration_apply policy
    Given a due integration and a policy that denies or closes `integration_apply`
    When the provider is due
    Then the run is deferred
    And `cycle_deferred` is emitted
    And the provider's next run reflects the deferral

  Scenario: approval and plan requirements are unattended deferrals
    Given a daemon rule with effect require_approval or require_plan
    When a sweep or provider run is due
    Then it does not start
    And `cycle_deferred` names the policy/plan requirement

  Scenario: daemon reload is atomic and fail-closed
    Given the policy file becomes invalid during reload
    When control reload or SIGHUP runs
    Then the previous policy remains active and `daemon_reload_failed` is
      emitted
```

---

## Feature: Policy v2 configuration subjects (CFG-5a)

```gherkin
@governance @policy @config @adr-051 @adr-095
Feature: Policy v2 rules match resolved option paths, surfaces and systems

  Scenario: policy v2 documents are validated fail-closed
    Given a policy document with version 2
    Then optional rule surfaces and option_paths are accepted
    And version 1 rules with surfaces or option_paths are rejected
      ("requires policy version 2")
    And present-but-empty surfaces or option_paths lists are rejected
    And more than 64 patterns per rule, more than 32 segments or 256 bytes per
      option-path pattern, or surfaces outside 1..=64 bytes fail at load
    And a rule with surfaces or option_paths must match a subject-bearing
      capability (config_propose, config_commit, config_handover, config_freeze,
      deploy_apply from CFG-5b-1)
    And an older binary rejects version 2

  Scenario: option-path patterns use explain quoting
    Given dotted patterns with optional JSON-quoted segments
    Then unquoted segments may contain `*` matched against one segment with
      policy glob semantics (only `*` is a wildcard)
    When the path is displayed by config explain
    Then non-glob patterns paste back and match their exact path
    And quoted segments are literal (including `*` and `?`)
    And `**`, empty or whitespace segments and malformed quoting are rejected

  Scenario: matching is effect-dependent on resolved paths and systems
    Given a version 2 rule with option_paths and a config subject
    And a config subject comes from compiled intents and resolved scope.systems
      (never from typed words), bounded to 1,024 paths and 256 systems
    Then an allow rule matches only when every subject path lies within some
      pattern and every system matches scope
    And a deny or require_approval rule matches when any path overlaps a
      pattern (either is a prefix of the other) or any system matches scope
    And a require_approval boot rule cannot be bypassed by adding a harmless
      path
    And surfaces match the subject surface by glob
    And max_hosts counts subject systems
    And first-match order, windows, defaults, conjunction and explicit peer
      grants are unchanged

  Scenario: restricted dimensions never match an absent subject
    Given a version 2 rule with surfaces or option_paths
    When the request has no config subject
    Then the rule does not match
    And version 1 documents ignore config and keep byte-identical decisions
    And version 2 without v2 fields decides like version 1
    And v1 signing bytes and policy_digest are unchanged

  Scenario: config operations carry policy subjects at defined times
    Given config_propose with changes
    When input validation and selector resolution succeed
    Then the subject is authorized before lock, write or proof evaluation
    And config_handover authorizes named intents before patch apply
    And config_freeze authorizes all intents before write
    And config_commit authorizes touched intents after head/tree/clean checks
      and before commit
    And config_check/explain/export/gate/init stay capability-only
    And intents unreadable for a subject fail closed with
      `config.policy_subject_unavailable`
    And subjects over bounds refuse `config.policy_subject_too_large`
```

---

## Feature: Config commit approvals and audit (CFG-5a)

```gherkin
@governance @approval @audit @config @adr-051 @adr-060 @adr-061
Feature: config_commit approvals bind ProposalDigest and config commits are audited under v2

  Scenario: config_commit approval metadata and digest binding
    Given the catalog operation config_commit
    Then its approval target accepts approvals with a required plan hash
    And the plan hash must be the bare 64-hex ProposalDigest
    And approval store v3 format, TTL bounds, pending limits, single use,
      expiry and self-approval checks are unchanged
    And a matching approval permits commit under v1 or v2 require_approval
    And a missing approval returns `policy.approval_required` with a hint to
      run `nod config commit --approval`
    And expired, used, wrong-capability and wrong-digest approvals return
      `policy.approval_invalid` with `expired`, `used`, `capability_mismatch`
      or `plan_mismatch`
    And a request without a digest under require_plan returns `plan.required`
    And evidence intent-set digest mismatch returns `config.evidence_mismatch`

  Scenario: reprove computes a fresh digest
    Given config_commit --reprove with no evidence record
    Then the fresh ProposalDigest is computed and a supplied digest or approval
      must match it
    And config_handover --commit carries no approval id and refuses
      `policy.approval_required` with the commit --approval hint

  Scenario: agents never approve any capability (global from CFG-5b-1)
    Given an approver actor with an agent identity
    When it approves any capability (direct create, pending request or stored
      approval use)
    Then it is refused with reason `agent_not_allowed`
    And a signed ApprovalAssertion with a LocalAgent approver is refused
      policy.approval_invalid with reason `agent_not_allowed`
    And agents may request and consume approvals
    And platform-signed ApprovalAssertion keeps existing behavior for other
      principal kinds

  Scenario: one bounded signed audit entry per version-2 config commit
    Given a version 2 policy document is loaded
    When config_commit succeeds
    Then one audit entry is recorded with operation `config`, outcome
      `committed`, capability `config_commit`, the consumed approval id when
      present, revision = commit id and redacted canonical JSON detail
      {proposal_digest, intent_set_digest, lock_digest, loader_digest,
      environment_digest, surface, systems[≤64], paths[≤64], truncated}
      of at most 4 KiB
    And no signed audit format/version change is made
    And the detail lists truncate at 64 items and set truncated=true
    And a failing audit write reports warning `config.audit_unavailable` on
      the commit receipt without rolling back the commit
    When an approval was consumed but the commit failed
    Then one audit entry with outcome `failed` is recorded
    And when no version 2 document is loaded no audit entry is recorded and
      behavior is unchanged
```

---

## Feature: Apply-side Policy v2, plan-bound deploy approvals and apply audit (CFG-5b-1)

```gherkin
@governance @policy @approval @audit @config @adr-051 @adr-095
Feature: deploy_apply uses a Policy v2 config-gate subject, plan-hash approval and v5 apply audit

  Scenario: deploy_apply derives its Policy v2 subject from the plan-bound config_gate
    Given a version 2 policy document is loaded and the plan carries config_gate
    When the gate record is loaded by digest
    Then GateRecord::verify_digest must hold
    And base intents come from record.base_commit and revision intents from
      record.revision_commit
    And the revision intent-set digest equals record.intent_set_digest
    And intent_set_delta ids equal record.changed_ids
    And either mismatch refuses `config.evidence_mismatch`
    And the subject has the selected surface, plan target hosts with inventory
      tags/roles and changed-intent paths (subject_basis delta)
    And a missing gate record or unverified/unavailable base uses all revision
      intent paths (subject_basis revision_full)
    And the config subject permit merges with step 1 (approval OR, plan OR,
      max_hosts min, canary hold max)
    And step 1 capability/host authorization remains unchanged

  Scenario: restricted apply rules fail closed without a subject
    Given a version 2 restricted rule matches deploy_apply for the actor
    When the plan has no config_gate subject
    Then it refuses `config.policy_subject_unavailable` (exit 3)
    And the same applies to wildcard or combined capability globs
    And restricted rules matching sync_apply fail closed with
      `config.policy_subject_unavailable` while the sync gate-required
      refusal remains `config.apply_gate_path_unsupported`
    And rollback_apply, sync_rollback, ADR-089 rollback and ADR-091 local
      rollback are exempt

  Scenario: one deploy approval binds the existing plan hash
    Given the existing GitOpsPlan.plan_hash covers config_gate gate_digest,
      base_revision, revision and base_unverified
    When deploy_apply requires approval from step 1 or step 2
    Then one single-use approval is consumed bound to that computed plan hash
    And no new approval field, store version, TTL or protocol is added
    And platform-signed ApprovalAssertion plan matching is unchanged
    And the plan binds the gate digest through plan_hash with the documented
      config_gate {name, status: passed, detail} convention; no ADR-091 wire
      field is added

  Scenario: agents never approve any capability
    Given an actor with an agent identity or a signed ApprovalAssertion with a
      LocalAgent approver
    When it attempts to approve any capability
    Then it is refused with reason `agent_not_allowed`
    And stored old agent approvals are refused on use
    And agents may still request and consume approvals

  Scenario: governed applies write one signed v5 audit entry
    Given a version 2 document is loaded and the F1 apply subject step ran
    When deploy_apply executes
    Then one extra audit entry has operation config, capability deploy_apply,
      outcome applied when every executed host completed (or resumed without
      failure) and failed otherwise, host local, revision gate commit, approval
      id when supplied/consumed and run_id matching deploy entries
    And detail is bounded <=4 KiB redacted canonical JSON
      {gate_digest, plan_hash, base_revision, revision, intent_set_digest,
      changed_ids[<=64], surface, systems[<=64], paths[<=64], subject_basis,
      truncated}
    And the entry is appended with record_strict after preflight_audit and an
      append failure merges into the completion error without rollback
    And version 1 or applies without the F1 subject write no extra entry

  Scenario: CFG-5a gaps are closed
    Given a Policy v2 subject system missing from host inventory
    Then subject derivation fails closed `config.policy_subject_unavailable`
      instead of inventing empty tags/roles
    And only a Completed rollout phase with concrete base revision and empty
      revision check verifies a gate base; Failed/Aborted/incomplete rollouts
      leave base_unverified true
    And config_subject_required detects restricted version 2 rules by actor
      and capability globs
```

---

## Feature: Configuration surface

```gherkin
@governance @config @adr-051 @adr-059
Feature: Policy and state paths are configurable

  Scenario: global policy flag and environment
    Given `--policy PATH` or `NOD_POLICY`
    When a CLI or MCP process starts
    Then the policy is loaded for the local layer and bound to every operation
    And a mandatory system policy at `/etc/nod/policy.toml` is also composed
    And `nod mcp --flake PATH` discovers `.nod.toml` from the flake root
    And MCP reloads policy per tool call

  Scenario: daemon policy via module
    Given `options.nod.daemon.policyFile = "/etc/nod/policy.toml"`
    When the module renders `nod-daemon`
    Then the file is installed at `/etc/nod/policy.toml` when it differs
    And `ExecStart` contains `--policy /etc/nod/policy.toml`

  Scenario: approvals state directory
    Given `NOD_STATE_DIR` is set
    Then the state root and private/shared layout use that directory
    And otherwise `/var/lib/nod` is used
```
