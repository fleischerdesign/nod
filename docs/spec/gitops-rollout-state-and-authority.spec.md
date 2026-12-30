# nod — GitOps Rollout State, Authority Epoch, Resume and Federation Specification

> Gherkin feature specification for ADR-078
> (`../adr/078-rollout-state-authority-resume-and-federation.md`), amended by
> ADR-085 for stale terminal-rollout supersession. It defines
> the persisted rollout state document, authority epoch and permit-sequence
> watermarks, semantic resume, changed-plan/corrupt-state handling, and
> federated controller/cross-scope validation. Pull permit protocol/worker
> behavior is in [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md);
> ownership overlap rules are in
> [daemon-ownership.spec.md](daemon-ownership.spec.md).

---

## Feature: Persisted rollout state document

```gherkin
@gitops @rollout @state @adr-078
Feature: Rollouts persist durable state in the shared state directory

  Scenario: document location, permissions and schema
    When a real GitOps rollout starts
    Then `<state-dir>/shared/gitops-rollout.json` is written atomically with
      mode 0660
    And it carries schema_version 2, revision, plan_hash, normalized scope,
      authority_epoch (> 0), phase, wave_index, build_groups, build_results,
      hosts, pending_permits, waves, optional plan snapshot, last_error,
      started_at and updated_at

  Scenario: phase and host/build state
    Then phases are planned, building, activating, rolling_back, completed,
      failed and aborted (only planned/building/activating/rolling_back are
      resumable)
    And build result states are pending, succeeded, failed and skipped with
      closure path, builder/store-closure provenance and failure
    And host states are pending, building, prepared, activating, permit_pending,
      deployed, unchanged, rolled_back, failed, skipped and unreachable with
      current/target closures, current_closure_digest, current_store_sources,
      detail, last health verdict and last_permit_sequence
    And current_closure_digest/current_store_sources are carried forward only
      for same current closure across rollouts (bounded/validated like permit
      store sources) and exposed in sync status for rollback permit
      pre-population
    And pending_permits are keyed by host with host, signed permit and optional
      ack

  Scenario: validation and normalization
    Given a state document with unsupported schema version, empty
      revision/plan_hash, zero epoch, invalid plan snapshot/hash, out-of-range
      wave_index, build-result key/target mismatch, pending permit binding
      mismatch, invalid permit/ack, invalid host closure digest/store sources,
      sequence above the host watermark or invalid target permit history
    When state is loaded or saved
    Then it fails closed with `gitops.rollout_state_invalid`
    And saves normalize scope target ordering/all normalization before write
    And a shared state write requires the shared directory and removes temp
      files atomically

  Scenario: previews do not write rollout state
    Given `nod plan`, `nod sync --plan` or `nod sync --dry-run`
    When preview runs
    Then no rollout state is created or mutated
```

---

## Feature: Authority epoch and monotonic permit sequence

```gherkin
@gitops @rollout @authority @adr-078
Feature: Rollout authority epochs and per-target permit sequences are durable

  Scenario: epoch selection
    Given no saved rollout state
    Then the plan authority epoch is 1
    Given a saved incomplete rollout with the same revision and equal
      normalized scope
    Then the saved epoch is reused so a matching plan can resume
    Given a saved completed/failed/aborted rollout, or a different revision or
      scope
    Then the next epoch is saved epoch + 1 (at least 1)
    And stale plans/permits from the old epoch are fenced

  Scenario: sequence watermarks carry across rollouts
    Given a previous rollout where host `target-a` reached permit sequence 7
    When a new rollout state is created from a new plan
    Then host `target-a` starts with `last_permit_sequence = 7`
    And hosts absent from the previous rollout start at 0
    And previous pending permits and build results are not reused
    And the next reserved sequence is strictly greater than the watermark and
      any pending sequence
    And the reserved sequence is persisted before issuing a permit
```

---

## Feature: Semantic resume after interruption

```gherkin
@gitops @rollout @resume @adr-078
Feature: An interrupted rollout resumes only when the recomputed plan matches

  Scenario: matching plan resumes
    Given a saved incomplete rollout with one host deployed and one pending
    And a persisted succeeded build result for the pending host
    When the same revision/scope plan is recomputed and matches semantically
    Then `RolloutResumed` is emitted with revision, plan_hash, authority_epoch,
      phase and wave_index
    And the saved plan/hash and epoch are used
    And completed hosts (`deployed`/`unchanged`) are skipped
    And the persisted succeeded build result is reused when its closure matches
      the declared output
    And remaining hosts deploy without duplicate activation
    And every saved host freshly observed with its current closure equal to the
      target closure is settled (`deployed`, or `unchanged` when it was
      `unchanged`) with current/target closures set to the target, detail/error
      cleared and fresh health recorded/queried
    And a host that matched the target while the daemon was down is refreshed
      even though it is absent from `changed_hosts` (stale `prepared`/`failed`
      entries do not survive)
    And resume forces fresh health verification even before
      `HEALTH_REFRESH_SECS` elapses, so `last_verified_rev` is set immediately
      once every always-on and present intermittent host is healthy (absent
      intermittent hosts are excused under ADR-090)
    And the rollout completes and persists `completed`

  Scenario: resumed rollout with every host already at target completes cleanly
    Given a saved incomplete rollout whose saved hosts include stale
      `prepared`/`failed` entries and old current closures
    And a fresh inspection observes every host's current closure equal to its
      target closure (no changed hosts)
    When the matching rollout resumes
    Then no host is activated
    And every saved host entry is settled with target current/target closures,
      cleared detail and fresh health
    And stale rollout `last_error` is cleared on `completed`
    And the fleet verified marker is set once every always-on and present
      intermittent host is healthy, with absent intermittent hosts excused
      (without manual state edits or waiting for the refresh interval)

  Scenario: resumed rollout with one host already at target and one deploying
    Given a saved incomplete rollout where host A is `prepared` with an old
      current closure and host B still drifted
    And host A's fresh observation already equals its target closure
    When the matching rollout resumes
    Then host A is settled with fresh health and target closure, not left stale
    And only host B is built/activated
    And the rollout completes with both hosts settled and the verified marker
      set once all always-on and present intermittent hosts are healthy

  Scenario: semantic plan comparison
    Then resume compares revision, normalized scope, action, source snapshot,
      authority, wave options (strategy, batch_size, concurrency, fail_fast,
      auto_rollback, canary_hold_secs, require_canary_healthy, last_hosts),
      per-target closure_attr/declared/target_closure/execution/depends_on/
      candidates for targets still needing work, active group primary
      candidates and active distribution sources/builder
    And live progress fields (current closure, drift/status, per-wave
      progress) may differ
    And when the saved plan snapshot is absent the full plan hash is compared

  Scenario: changed plan is refused and reset
    Given a saved incomplete rollout
    When the recomputed plan differs semantically
    Then `RolloutReset` is emitted with code `gitops.plan_changed` and old/new
      revision/plan hash detail
    And the saved state is marked `aborted` with that error and pending permits
      cleared (apply path)
    And the apply/sync operation returns typed `gitops.plan_changed` (kind
      refused, exit 3)
    And no build or activation mixes the old and new revisions
    And a preview returns the error without mutating saved state

  Scenario: corrupt or inconsistent state is reset
    Given an unreadable or inconsistent rollout state document
    When a rollout runs
    Then `RolloutReset` is emitted with code `gitops.rollout_state_invalid`
    And an apply path resets the store and continues with a fresh rollout
    And a preview returns the typed error without mutating state

  Scenario: stale terminal failure is superseded by a clean no-change cycle
    Given a saved rollout in terminal `failed` or `aborted` phase
    When a reconciliation finds every selected host reachable and already
      matching the desired closures (no changed hosts, no failed declaration)
    Then the stale terminal document is replaced with a valid `completed`
      state for the current revision/plan
    And the new state has no `last_error`, fresh completed host states with
      the observed current closures, the next authority epoch and preserved
      per-host permit sequence watermarks
    And stale terminal state forces a full evaluation instead of the
      revision-unchanged fast path
    And an active/incomplete rollout is never overwritten this way; matching
      incomplete rollouts still complete through the semantic-resume path
      preserving their saved plan/hash/started_at
    And unreachable/unsettled or failed-declaration cycles leave the stale
      state untouched
    And previews still write no rollout state
```

---

## Feature: Federation, self scope and cross-scope validation

```gherkin
@gitops @federation @ownership @adr-078
Feature: Multiple GitOps workers are allowed only with disjoint scopes

  Scenario: disjoint controllers pass ownership
    Given two enabled declared GitOps controllers with scopes targeting exact
      different hosts or different explicit tag/role values
    When preflight and `daemon_ownership` run
    Then no overlap conflict is reported
    And runtime-only/builder/pull hosts do not participate

  Scenario: overlapping controllers are refused
    Given two enabled declared GitOps controllers whose normalized scopes may
      overlap
    When one starts
    Then startup fails `ownership.overlap` with sorted conflicting hosts

  Scenario: cross-scope dependency fails plan creation
    Given selected host A declares `dependsOn = ["B"]`
    And host B is not in (or equals A in) the selected GitOps scope
    When sync or fleet plan/deploy builds the plan
    Then plan creation fails with typed `gitops.cross_scope_dependency`
    And no build or activation happens
    And a dependency on a different selected host in the same scope is
      accepted and participates in wave ordering

  Scenario: self-scoped reconciler
    Given a node configures `node.gitops` scope `[self]`
    When its GitOps worker runs
    Then it reconciles the single self host through the same pull-based
      worker without a coordinator
    And ownership accepts the self scope

  Scenario: no multi-writer or consensus claim
    Then single-writer per (repo, branch, scope) is declared scope + startup
      preflight + GitOps lock/epochs
    And no leader election, consensus service, CRDT or multi-writer guarantee
      is provided
```

---

## Feature: Availability-aware verification and late intermittent host convergence

```gherkin
@gitops @availability @catch-up @adr-090
Feature: Sleeping client hosts do not block verified revisions or stall integrations

  Scenario: Offline intermittent host does not block verification or applied
    Given the revision is unchanged and proven applied
    And an always-on host is reachable fresh healthy
    And an intermittent host is offline or missing memory
    When verification is due
    Then the fast path still probes the offline intermittent host on its backoff schedule
    And the verified marker advances without the absent host
    And the report marks the intermittent host pending (Unreachable) without making applied false
    And an always-on offline/misconfigured host or a misconfigured intermittent host keeps verified false

  Scenario: Daemon integration snapshot loads once always-on hosts verify
    Given the daemon has a GitOps worker and integrations enabled
    And a client host is declared intermittent and offline
    When the verified revision is produced
    Then the integration snapshot loads from the checkout at `last_verified_rev`
    And an already-loaded snapshot keeps running while a later always-on outage blocks a new verified revision

  Scenario: Returning intermittent host catches up without a new rollout record
    Given the revision is unchanged and `last_verified_rev == head`
    And a completed rollout record exists for `head`
    And only intermittent hosts drifted while offline
    When the next sync cycle observes those hosts
    Then only those hosts build, activate and health-verify to the head declarations
    And before/after-hosts integration phases are not executed
    And the saved rollout stays `completed` with the same plan hash, revision and authority epoch
    And existing saved host entries update to deployed/rolled_back/failed with closures/health/detail
    And pull targets reuse the saved rollout permit context and per-host sequence watermarks
    And a host without a matching saved entry deploys without creating a rollout record

  Scenario: Late return never rewinds verification or rolls back always-on hosts
    Given a late returning intermittent host succeeds or fails
    Then `last_verified_rev` and `verified_history` are never rewritten or rewound
    And always-on hosts are not automatically rolled back
    And failure records backoff and a failed/rolled-back host entry without flipping the rollout phase to failed/in_progress
    And a crash mid-catch-up converges on the next cycle
    And a changed revision or non-intermittent drift uses the normal rollout path

  Scenario: Status shows availability and pending vs blocking state
    Then `sync_status` exposes per-host availability and pending marker with serde defaults
    And `SyncHostStatus.detail` exposes unreachable/misconfigured/deferred reachability reasons with serde defaults while `error` remains the declared-closure failure
    And `nod sync status` distinguishes pending/absent intermittent hosts, blocking always-on/misconfigured hosts and failed hosts
    And `nod sync status --drift` renders the per-host reachability detail
```

---

## Feature: Preserved rollout semantics and observability

```gherkin
@gitops @rollout @observability @adr-078
Feature: Rollout policies and status remain observable across resume/reset

  Scenario: rollout semantics preserved
    Then all/canary/batch waves, dependsOn ordering, last_hosts, concurrency,
      canary_hold_secs/require_canary_healthy gates, fail-fast,
      auto_rollback/health verification, downgrade/signature checks, audit,
      events, metrics and approval plan binding retain their behavior
    And pre-activation failures never trigger rollback
    And build/distribution failures never trigger activation rollback

  Scenario: status and metrics expose rollout state
    Then `sync_status` includes optional `rollout` and `rollout_error`
    And `nod sync status` renders rollout revision, phase, wave, epoch, plan
      hash, pending permits and per-host states
    And daemon `RuntimeSnapshot.rollout` summarizes the latest cycle revision/
      plan hash, applied/verified counts, persisted phase/wave/epoch, pending
      permits and finish time
    And daemon JSON and Prometheus metrics expose `rollout_resumes` and
      `rollout_resets` (`nod_rollout_resumes_total`, `nod_rollout_resets_total`)
    And events `rollout_resumed` and `rollout_reset` are emitted on the
      corresponding paths

  Scenario: apply paths persist vs previews
    Then sync apply and deploy_apply create/update rollout state for real runs
    And sync/deploy previews do not build, activate or mutate rollout state
```
