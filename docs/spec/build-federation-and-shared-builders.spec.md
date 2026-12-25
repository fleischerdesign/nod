# Build Federation and Shared Builder Grants (D3)

Status: implemented by Phase D3. Related: ADR-077, ADR-078, ADR-081,
[distributed-build-core.spec.md](distributed-build-core.spec.md).

## Builder grants and admission

Builders declare explicit per-coordinator slot grants under
`[build].coordinator_quotas` (module `nod.node.build.coordinatorQuotas`),
keyed by `node:<hex>`, `authority:<id>`, authority id or coordinator hex.
When grants are configured, any coordinator without a matching grant is
rejected typed (`build.quota_exceeded`) before slot accounting. Builder
policy hooks (`BuildPolicyPort`) may additionally deny/require approval for
leases with actor `node:<coordinator>`; coordinator allowlists/trust anchors
still gate authenticated peers.

Admission is authoritative and local to the builder:

1. explicit grant lookup and per-coordinator quota cap
   (`active coordinator slots + requested > quota` -> `build.quota_exceeded`);
2. global slot ceiling (`active slots + requested > build.slots` ->
   `build.slot_exhausted`);
3. federated fairness reservation: when at least two grants exist and global
   slots >= grant count, an idle granted coordinator keeps a one-slot
   reservation, so one coordinator cannot occupy all global slots and starve
   another grant holder; a request that would consume the reserved capacity is
   refused `build.slot_exhausted` without mutating state;
4. lease state/keyed write-ahead persistence happens before the signed
   acceptance/refusal, and duplicate leases remain idempotent.

Multiple coordinators therefore share one builder without double booking,
oversubscription or consensus. Deployment scopes/dependencies remain
disjoint per G3; builder pool membership is independent of scope but trust
and grants are explicit. Cancellation/crash recovery accounts slots per
coordinator from persisted lease state.

## Policy, audit, events, metrics, usage

- Every accepted/rejected/cancelled lease emits the existing build lifecycle
  events and builder audit entries (`accepted`/`rejected`/`cancelled`), which
  daemon event/metrics bridging counts (`nod_build_leases_*`,
  `nod_build_steps_*`, policy denials, verification failures).
- Builder usage records include builder/campaign/step/lease/attempt counters
  and are exposed through the daemon usage sink (bytes in/out) and campaign
  state usage; no secrets appear in grants, events, audit or metrics.
- Coordinator quotas deny unapproved federated coordinators; builder policy
  denial is typed and emits `BuildPolicyDenied`.

## Tests

- `crates/nod-infrastructure/tests/build_distributed_d2.rs`:
  `d3_federated_shared_builder_enforces_quotas_fairness_and_denial` covers
  two coordinators with explicit grants, fairness reservation, global
  no-double-booking denial, unapproved coordinator denial, events/audit and
  per-builder usage recording; existing builder admission test covers
  duplicate/replay/cancel/recovery and global slots.
- `tests/nixos/vm-gitops-federation.nix` boots two independent GitOps
  controller daemons sharing one explicit distributed builder with per-
  coordinator one-slot grants and two global slots; both campaigns complete
  real Nix builds and roll out separate targets, while builder metrics/state
  show quota rejections, both coordinator identities and no overcommitted
  slots.
