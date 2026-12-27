# ADR-083: Builder Federation and Shared Builders Across Coordinators

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-25
- **Deciders:** maintainers
- **Refines:** ADR-005 (fleet concurrency), ADR-050 (fleet ownership and deployment locks), ADR-068 (remote trust, policy, approvals and authority), ADR-077 (builder pool placement and distribution), ADR-078 (rollout state, authority, resume and federation), ADR-081 (distributed build leases, fencing, protocol feature and config)
- **Related:** ADR-080 (generic build graph protocol and adapter SPI), ADR-082 (verification modes and rebuild verification), [build-federation-and-shared-builders.spec.md](../spec/build-federation-and-shared-builders.spec.md), [distributed-build-core.spec.md](../spec/distributed-build-core.spec.md), [gitops-distributed-build.spec.md](../spec/gitops-distributed-build.spec.md), [gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md), [verification-matrix.md](../verification-matrix.md)


> **Amended 2026-12-27 (ADR-084):** federated builders require explicit
> node identity/enabled Iroh, store serving (`store.serve` capability +
> `[store.serve].enabled`) and explicit store trust/peer grants
> (`[store.trust].trusted_nodes`, `[peers.<coordinator>].store_serve`/peer
> grants) rather than artifacts; native Nix outputs are published/verified as
> store closures (`StoreClosureRef`/`BuildContentRef`) with schema-v2 build
> state/messages (`build-graph-v2`), retained output acknowledgements and
> publication TTL `[store.cleanup].published_root_ttl_secs`. Quotas, local
> admission order, fairness reservation and no shared rollout authority are
> unchanged. Cross-node graph documents remain generic artifact content and
> fail typed `artifact.unavailable` during remote dispatch/transfer when
> `[artifacts]` is disabled.

## Context

A build farm or federated fleet has several independent GitOps
controllers/scopes that want to share one or more builders with explicit
capacity grants. Deployment scopes and rollout authority are deliberately
disjoint (ADR-078): two controllers may own different targets, but their build
campaigns can still target the same builder pool. Without a local admission
rule, two coordinators could double-book a builder's global slots, starve each
other or both claim authority over the same campaign.

The distributed build design brief rules out consensus, leader election, CRDTs
and a central scheduler service. Each campaign has one coordinator authority;
builders enforce local slots, explicit per-coordinator grants/quotas and
signed leases/fencing. Shared builders must remain correct under concurrent
coordinators, restarts, offline builders and hostile/replayed messages.

## Decision

### 1. One campaign authority; shared builder capacity as explicit grants

- Every distributed build campaign has one coordinator node/authority identity
  with a persisted monotonic authority epoch and sequence. Takeover increments
  the epoch and invalidates outstanding leases/fencing tokens; old results are
  rejected (`build.stale_fencing`/`build.authority_lost`/`build.lease_expired`).
  There is no consensus or leader election among coordinators.
- A builder is shared across coordinators only through explicit configuration
  and local policy. `[build].coordinator_quotas` maps coordinator keys to
  per-coordinator slot caps (1..=1024, at most 1024 entries). Accepted key
  forms are the coordinator's `node:<64-hex>` actor, `authority:<authority-id>`,
  the authority id itself or the coordinator node hex. Keys are trimmed,
  bounded and control/whitespace-free.
- When `coordinator_quotas` is empty, no per-coordinator quota map is enforced:
  leases are still authenticated, checked against the optional coordinator
  allowlist/policy and global `build.slots`. When the map is non-empty, every
  coordinator must match a configured grant; a coordinator without a matching
  grant is refused typed (`build.quota_exceeded`) before slot accounting.
- The builder worker derives an optional explicit coordinator allowlist from
  configured `node:<hex>` quota keys and trust anchors; an empty allowlist
  accepts any authenticated coordinator subject to policy. Policy hooks
  (`BuildPolicyPort`, actor `node:<coordinator>`) may additionally deny or
  require approval for leases.
- Quota grants never grant deployment/rollout authority. GitOps deployment
  scopes stay disjoint, ownership preflight and `depends_on` cross-scope
  rejection are unchanged (ADR-078); builder pool membership is independent of
  deployment scope. A shared builder does not become a shared rollout writer.

### 2. Builder admission is authoritative and local

`BuildBuilderWorker::handle_lease` runs locally on the builder in this order,
before acknowledging a lease:

1. verify the lease signature/validity window, tenant/trust-domain binding,
   authenticated peer equals `coordinator_node_id`, `builder_node_id` targets
   this node, nonce/replay state, authority epoch/sequence and fencing rules;
2. check the optional coordinator allowlist and policy hook;
3. check local free space against `[build].min_free_bytes` (`build.disk_full`);
4. validate/replay-check the lease against persisted private builder state
   (duplicate leases are idempotent, stale/conflicting leases are rejected
   `build.lease_conflict`/`build.stale_fencing`);
5. compute requested slots across all steps in the lease and enforce:
   - global slot ceiling (`active + requested > build.slots` →
     `build.slot_exhausted`);
   - per-coordinator quota (`active_for_coordinator + requested > grant` →
     `build.quota_exceeded`);
   - fairness reservation (below);
6. persist the accepted lease write-ahead in
   `<state>/private/build/state.json` (mode `0600`, schema version 2, bounded lease/
   nonce/result history); a failed save rolls back the in-memory state and
   refuses the lease so a failed admission cannot consume slots/replay state;
7. return a signed `BuildLeaseAck` (`accepted=true`, `queued=true`) and emit
   lease accepted event/audit entry. Rejection returns a signed ack with a
   stable typed `reason_code` and does not mutate state.

Admission state is local and authoritative. No coordinator can reserve a
builder slot remotely; coordinators react to rejection by retrying the next
eligible candidate (transient slot/quota rejections keep the candidate
eligible, per ADR-081) or failing typed when the retry budget is exhausted.
Disk-full, slot/queue exhaustion and offline builders are typed failures, never
silent oversubscription.

### 3. Fairness without consensus

When at least two grants are configured and global slots are at least the grant
count, an idle granted coordinator keeps a one-slot reservation. A request from
a busy coordinator that would consume the reserved capacity is refused
`build.slot_exhausted` without mutating state; the reserved coordinator can
use it. Active slot accounting is derived from persisted builder lease state
per coordinator, so restart/crash recovery preserves the same admission
decisions and quota usage. The reservation is a deterministic local tie-break,
not a global fair-share scheduler.

A builder's global slots are the hard capacity ceiling across all coordinators
and campaigns. Per-coordinator quotas are caps below that ceiling; no
coordinator can hold or be assigned more active lease slots than its grant.
Builder-side fairness/quota rejections are visible in lease rejection
reason codes, events, audit and metrics (`build_leases_rejected`,
`build_leases_cancelled`, `build_active_slots`, etc.).

### 4. Federated GitOps campaigns

- Each GitOps coordinator independently plans per-target distributed build
  plans and embeds them in its own `GitOpsPlan.distributed_build`/plan hash;
  changing source/graph/adapter/pool/candidates/verification invalidates that
  coordinator's approvals (ADR-081). Campaign state lives in each coordinator's
  shared state (`<state>/shared/build-campaigns/<campaign-id>.json`), isolated
  from other coordinators' state directories.
- `BuildCandidate` lists are derived from the coordinator's configured pool/
  inventory and trust policy. A builder shared by federated coordinators must
  appear as an eligible candidate in each coordinator's plan; its node id and
  advertised capabilities/platforms/features/slots determine eligibility.
  Explicit grants/quotas on the builder determine admission at execution time.
- Remote builder results carry signed provenance (builder node, campaign, plan
  hash, graph digest, lease/fencing, action/input digests, store closure
  evidence/reference and NAR/closure digests); builders need explicit store
  serving/trust grants, not artifacts/cache, for native outputs.
  Each coordinator verifies results under its own verification policy
  (ADR-082) and rejects stale/foreign-epoch/foreign-tenant/revoked results.
- Revocation/key rotation/policy reload applies to subsequent leases and
  results per the existing trust/authority model; a revoked coordinator or
  builder cannot obtain or complete new work. In-flight leases drain/fail per
  policy and typed rejection.

### 5. Policy, audit, events, metrics and usage

- Policy capability mapping is explicit for build operations/capabilities:
  `build.execute`, `build.plan`, `build.status`, `build.cancel`, and the
  catalog `build_*` operations map to their own policy capability names (not
  to the generic fallback). Policy actors are open patterns; coordinator actors
  appear as `node:<hex>`, local accounts/agents as configured.
- Build lifecycle events include campaign/lease/step/verification/policy/
  revocation kinds (`build_campaign_*`, `build_lease_*`, `build_step_*`,
  `build_verification_failed`, `build_policy_denied`, `build_revoked`); signed
  audit records use operation `build` with outcomes such as `planned`,
  `started`, `resumed`, `accepted`, `rejected`, `cancelled`, `completed`,
  `failed`, `verified`, `denied` and carry plan hash/campaign/lease/fencing
  detail without secrets.
- Daemon metrics expose build counters/gauges in JSON and Prometheus
  (`nod_build_*_total` counters plus `nod_build_active_leases`,
  `nod_build_active_steps`, `nod_build_queue_depth`, `nod_build_active_slots`,
  `nod_build_total_slots`); usage records per campaign/step/builder/lease/
  attempt include bytes in/out, output bytes/count, wall time, attempts and
  cache hits, surfaced through the daemon usage sink and campaign state.
- No secrets appear in grants, quotas, leases, results, events, audit, usage or
  metrics.

### 6. Tests and limits

- Federation/quota/fairness tests:
  `crates/nod-infrastructure/tests/build_distributed_d2.rs`
  (`d3_federated_shared_builder_enforces_quotas_fairness_and_denial` covers two
  coordinators, explicit grants, fairness reservation, global no-double-booking,
  unapproved coordinator denial, events/audit/usage; existing admission tests
  cover duplicate/replay/cancel/recovery and global slots).
- D4 hardening: `crates/nod-infrastructure/tests/build_hardening.rs` covers
  wrong-peer/wrong-target lease admission rejection, state rollback on save
  failure, duplicate/lost results, cancellation, epoch takeover races and
  policy denial reload. Domain properties in
  `crates/nod-domain/tests/build_hardening_properties.rs` cover candidate
  fairness/retry budget and fencing/state invariants.
- `tests/nixos/vm-gitops-federation.nix` boots two independent GitOps
  controller daemons sharing one explicit distributed builder with
  per-coordinator one-slot grants and two global slots; both campaigns complete
  real Nix builds and roll out separate targets while quota rejections,
  coordinator identities, active slots and no overcommit are observed in
  builder metrics/state.
- Explicit limits: no cross-coordinator consensus/global fair-share scheduler,
  no dynamic membership or distributed lock service; quotas/grants are static
  builder configuration; one campaign has one authority and one writer per
  shared campaign document; a builder's local state is the source of truth for
  its slots/leases; deployment scopes remain disjoint and not shared by build
  federation.

## Consequences

- Multiple independent coordinators can safely share a builder pool without
  double booking or a consensus service; admission decisions are local,
  deterministic and auditable.
- Operators must configure grants for every coordinator when quotas are used;
  an unconfigured coordinator fails closed rather than competing for capacity.
- The trust boundary stays explicit: shared capacity does not imply shared
  rollout authority, and verification mode/policy remains per campaign.

## Rejected alternatives

- **Global scheduler or consensus/leader election for builder capacity** —
  contradicts the one-authority/no-consensus design and adds a new service,
  transport or availability dependency.
- **Optimistic shared slot counters without admission** — allows double
  booking and cannot be enforced when coordinators are offline or malicious.
- **Let quotas authorize deployment/rollout scope** — conflates capacity with
  rollout authority and breaks disjoint-scope federation rules (ADR-078).
- **Rely on the generic policy capability fallback for build actions** — would
  authorize build operations under the wrong capability; explicit mappings are
  required.
- **Use unknown/custom coordinator identifiers as implicit grants** — grants
  are explicit configuration keys; missing grants fail closed; builder store
  trust/serving grants are likewise explicit (`[store.trust].trusted_nodes`,
  `[peers.<coordinator>].store_serve`).

## Implementation

Domain: `crates/nod-domain/src/build/{config,builder_state,lease,message,state}.rs`
(quota config/validation, builder lease/fencing/replay state, signed
messages). Application: `crates/nod-application/src/{build_worker,build_campaign,build_protocol,governance}.rs`
(admission order, fairness reservation, multi-coordinator campaigns, policy
mapping). Infrastructure: `crates/nod-infrastructure/src/build/{builder_state,state,campaign_lock}.rs`
and `crates/nod-node/src/daemon/runtime.rs` (private builder state, shared
campaign state, claim loop, composite protocol handler). The requirements and
scenarios are recorded in
[build-federation-and-shared-builders.spec.md](../spec/build-federation-and-shared-builders.spec.md);
the real shared-builder proof is `tests/nixos/vm-gitops-federation.nix`.
