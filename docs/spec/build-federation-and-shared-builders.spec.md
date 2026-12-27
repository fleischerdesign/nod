# Build Federation and Shared Builder Grants

Status: implemented (D3), hardened and verified (D4; store-closure outputs and
store trust grants per ADR-084). Related: ADR-077, ADR-078, ADR-081, ADR-083,
ADR-084,
[distributed-build-core.spec.md](distributed-build-core.spec.md),
[gitops-distributed-build.spec.md](gitops-distributed-build.spec.md).

## Builder grants and admission

Builders declare explicit per-coordinator slot grants under
`[build].coordinator_quotas` (module `nod.node.build.coordinatorQuotas`),
keyed by `node:<64-hex>`, `authority:<id>`, authority id or coordinator hex.
Keys are trimmed, bounded (<=256) and control/whitespace-free; at most 1024
entries; each quota is 1..=1024 slots. When no grants are configured, no
per-coordinator quota map is enforced (leases still require authenticated
coordinator identity, optional allowlist/policy and global slots). When grants
are configured, any coordinator without a matching grant is rejected typed
(`build.quota_exceeded`) before slot accounting. Builder policy hooks
(`BuildPolicyPort`, actor `node:<coordinator>`) may additionally deny/require
approval for leases; coordinator allowlists/trust anchors still gate
authenticated peers.

Admission is authoritative and local to the builder:

1. verify lease signature/validity/tenant binding, authenticated peer equals
   `coordinator_node_id`, `builder_node_id` targets this builder, nonce replay,
   epoch/sequence/fencing and optional coordinator allowlist/policy;
2. check disk preflight (`min_free_bytes` → `build.disk_full`);
3. validate/replay-check the lease against persisted private state
   (duplicates are idempotent, stale/conflicting leases typed);
4. explicit grant lookup and per-coordinator quota cap
   (`active coordinator slots + requested > quota` → `build.quota_exceeded`);
5. global slot ceiling (`active slots + requested > build.slots` →
   `build.slot_exhausted`);
6. federated fairness reservation: when at least two grants exist and global
   slots >= grant count, an idle granted coordinator keeps a one-slot
   reservation, so one coordinator cannot occupy all global slots and starve
   another grant holder; a request that would consume the reserved capacity is
   refused `build.slot_exhausted` without mutating state;
7. lease state/keyed write-ahead persistence happens before the signed
   acceptance/refusal; a failed save rolls back in-memory admission state and
   the duplicate-lease path remains idempotent.

Multiple coordinators therefore share one builder without double booking,
oversubscription or consensus. Deployment scopes/dependencies remain disjoint
per G3; builder pool membership is independent of scope but trust and grants
are explicit: builders require node identity + enabled Iroh, `store.serve` +
`[store.serve].enabled` (not `[artifacts]`) and publish native Nix outputs as
store closures (`StoreClosureRef`/`BuildContentRef`), with coordinator trust
via `[store.trust].trusted_nodes` and peer `store_serve` grants. Cross-node
graph documents remain generic artifact content, still require `[artifacts]`
and fail typed `artifact.unavailable` during remote dispatch/transfer when
disabled.
Cancellation/crash recovery accounts slots per coordinator from persisted lease
state. Each campaign has one coordinator authority/epoch/sequence; takeover
invalidates outstanding leases/fencing tokens.

## Policy, audit, events, metrics, usage

- Every accepted/rejected/cancelled lease emits the build lifecycle events and
  builder audit entries (`accepted`/`rejected`/`cancelled` with audit operation
  `build`), which daemon event/metrics bridging counts (`nod_build_leases_*`,
  `nod_build_steps_*`, policy denials, verification failures).
- Policy mappings are explicit for build capabilities/operations (`build.execute`,
  `build.plan`, `build.status`, `build.cancel`), not the generic fleet-status
  fallback; approvals bind `plan_hash`; policy reload/policy denial is typed
  (`build.policy_denied`/`build.approval_required`) and emits `BuildPolicyDenied`.
- Builder usage records include builder/campaign/step/lease/attempt counters
  (bytes in/out, outputs size/count, wall time, attempts, cache hits) and are
  exposed through the daemon usage sink and campaign state; no secrets appear
  in grants, events, audit, usage or metrics.
- Coordinator quotas deny unapproved federated coordinators; shared capacity
  never grants rollout/deployment authority or weakens target trust checks.

## Tests and limits

- `crates/nod-infrastructure/tests/build_distributed_d2.rs`:
  `d3_federated_shared_builder_enforces_quotas_fairness_and_denial` covers
  two coordinators with explicit grants, fairness reservation, global
  no-double-booking denial, unapproved coordinator denial, events/audit and
  per-builder usage recording; existing builder admission test covers
  duplicate/replay/cancel/recovery and global slots.
- `crates/nod-infrastructure/tests/build_hardening.rs`: D4 admission
  rejection for wrong peer/wrong target, builder state write-ahead save
  failure rollback, duplicate/lost results, cancellation and epoch-takeover
  races, policy reload denial and crash/restart recovery.
- `crates/nod-domain/tests/build_hardening_properties.rs`: candidate selection
  fairness/retry/fallback and lease/fencing/state invariants.
- `tests/nixos/vm-gitops-federation.nix` boots two independent GitOps
  controller daemons sharing one explicit distributed builder with
  per-coordinator one-slot grants and two global slots; both campaigns
  complete real Nix builds and roll out separate targets, while builder
  metrics/state show quota rejections, both coordinator identities, completed
  campaigns and no overcommitted slots (active slots <= 2).
- `tests/nixos/vm-gitops-distributed.nix` also exercises builder quota
  grants for a single controller with two builders, offline failover,
  controller restart/resume, `RebuildVerify` mismatch refusal and policy
  denial.
- Limits: grants/quotas are static builder configuration; the one-slot
  reservation is a deterministic local fairness tie-break, not a global
  fair-share scheduler; no consensus, leader election, CRDT, dynamic
  membership or shared rollout authority is implemented; a campaign has one
  authority and every campaign document has one shared-state writer lock.
  `vm-gitops-federation` enables `[artifacts]` with a 16 KiB blob cap only for
  graph documents; native closures use core store-path distribution with
  cache/artifacts not required for closure transfer.
