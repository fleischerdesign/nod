# GitOps Distributed Build Integration

Status: implemented (D3, hardened D4; store-closure transport per ADR-084).
Related: ADR-077, ADR-078, ADR-080, ADR-081, ADR-082, ADR-083, ADR-084,
[distributed-build-core.spec.md](distributed-build-core.spec.md),
[build-rebuild-verification.spec.md](build-rebuild-verification.spec.md),
[build-federation-and-shared-builders.spec.md](build-federation-and-shared-builders.spec.md).

## Configuration

`GitOpsBuildConfig` (`[gitops.build]`, module `nod.node.gitops.build`) adds:

- `distributed`: `off` (default) | `auto` | `required`;
- `verification`: `trusted-builder` (default) | `content-addressed` |
  `rebuild-verify`.

Validation fails closed:

- `distributed = off` with a non-default `verification` is rejected as a
  no-op/contradictory configuration (`gitops.build.verification requires
  gitops.build.distributed = auto or required`);
- `distributed = auto|required` requires non-empty `[build].adapters` (node
  config validation) and a bound runtime adapter registry at plan/apply time;
- an `auto` fallback to the existing single-builder closure path is selected
  only when effective verification is `trusted-builder` and the planner error
  allows auto fallback (adapter/not-distributable/verification/feature/no-
  eligible-builder); stronger verification never silently downgrades and
  `RebuildVerify`/`ContentAddressed` unsupported/missing policy/candidate
  failures stay typed;
- the NixOS module mirrors `nod.node.gitops.build.distributed`/`verification`
  and asserts that non-off distributed modes require `nod.node.build`,
  non-default verification requires distributed `auto|required`, and
  `required` requires a configured build adapter;
- `[gitops.build]` placement/pool fields (`pool`, `allow_self_build`,
  `allow_local_fallback`, `max_parallel`) and `[gitops.pull]` keep their
  existing semantics; `distributed = "off"` preserves the GitOps 2.0 plan/
  hash/behavior byte-for-byte.

## Plan and plan hash

Planning (`nod plan`, `fleet_plan`, `sync --plan/--dry-run`, daemon sweep
preview) evaluates the pinned source snapshot for each planned target and
builds a deterministic `BuildPlan` without invoking an executor/verifier or
activating anything. GitOps candidates are derived from pool/target selectors
against inventory builder nodes advertising `build.execute`, `store.serve`,
the configured adapter and declared platforms/features/slots:

- local candidates use `[build].platforms` when set, otherwise the current
  runtime platform; local requires `is_build_builder` and `store.serve`
  enabled (artifacts are not required for native closures);
- remote candidates require the host's node config to advertise
  `build.execute` (or expected capability), `store.serve`, the adapter,
  node identity + enabled Iroh transport and explicit non-empty `platforms`
  (remote candidates without explicit platforms are skipped);
- `exact`, `tag:`, `role:`, `local` and `target` pool selectors expand
  deterministically, duplicates removed by candidate id; an empty pool with
  `allow_self_build` allows an eligible target only;
- trusted-builder mode derives explicit trusted builder node ids from
  `[store.trust].trusted_nodes`; stronger modes set
  `allow_untrusted_verified_builders` but still require adapter/verification
  support and canonical verification.

When enabled, `GitOpsPlan.distributed_build` carries the mode, verification
policy and per-target entries (`host`, `closure_attr`, status
`distributed|fallback`, full `BuildPlan` when distributed, or bounded fallback
reason). The nested plan carries graph digest, build plan hash, verification
policy, normalized pool selectors, ordered candidates, trust policy, authority
and limits. Because the GitOps plan hash covers this field, changing source/
graph/adapter/pool/candidates/verification invalidates approvals and requires
a new plan (`verify_distributed_summary` recomputes and compares mode,
verification, target set, per-target status, plan hash/graph digest or
fallback reason). When disabled, `distributed_build` is omitted from
serialization and the GitOps plan/hash is compatible with the existing `off`
path.

`RebuildVerify` planning requires at least two distinct eligible builder node
ids per step; fewer fails typed at plan/validate time (`build.verification_failed`)
rather than dispatching an unverifiable plan.

## Apply and distribution

`sync_apply` and `deploy_apply`:

1. verify policy/approval against the computed composite GitOps plan hash
   before any build, transfer or activation;
2. recompute the distributed summary and verify every target plan/fallback
   decision still matches the approved summary (`build.plan_mismatch`);
3. run each `distributed` target through the daemon-shared
   `BuildCampaignCoordinator` (or an ephemeral CLI/AppContext coordinator when
   no daemon coordinator is bound), resuming a persisted incomplete campaign
   under the same authority/epoch; `fallback` targets keep the existing G2
   placement path;
4. convert the completed campaign's verified target output into a
   `RealizedClosure` with builder node id, `StoreClosureRef` (root, closure
   digest, source node id/source ticket; tickets are public addressing
   metadata, not secrets) and source provenance, then feed the existing
   G2/G3 target store-closure distribution, pull-permit, trust verification
   and rollout paths unchanged.

Cross-node graph builds with remote builders require `[artifacts] enabled =
true` for graph documents/opaque adapter content and fail typed
`artifact.unavailable` during dispatch/remote transfer (before lease/transfer)
when disabled; native closure transfer never requires artifacts/cache.
Accepted build outputs remain published until
`[store.cleanup].published_root_ttl_secs` while rejected/unservable outputs
release serving references; cached output reuse verifies signed evidence
against plan trust/local identity and rebuilds legacy unsigned records.

Build/distribution failures are pre-activation failures: the target fails and
no activation/rollback occurs on untouched targets. Final closures are served
from the final builder store-closure source (or the executor's imported store)
with core `store.serve`/`store.pull` (`store-path-v1`) and pull-permit flows.
Expected closure path/closure digest and target proof validation stay enforced.
Native closures need neither `[artifacts]` nor `[cache]`.

Pull-mode builders additionally run a daemon claim loop for configured
coordinator peers (`[build].pull_mode`; claim targets are derived from
configured `[peers.<name>]` node ids matching `coordinator_quotas`,
`[coordinator]` and `[authority]`) when policy authorizes their claims.

## Daemon and observability

The daemon binds one shared coordinator to the protocol server (composite
handler routes lease/cancel/ack to the builder worker and claim/progress/
result to the coordinator), so builder result messages arrive on the same
campaign runtime that GitOps sweeps drive. Build stages share the build
registry wired with the daemon store distribution and optional artifact
service, using `RemoteBuildArtifactTransfer` to move native store closures
through core store-path distribution and graph documents/opaque external
content through generic artifacts over Iroh. Cross-node distributed graph
builds still require `[artifacts]` enabled for graph-document/opaque adapter
content and fail typed `artifact.unavailable` during remote dispatch/transfer
when disabled; closures do not require artifacts/cache.

Daemon snapshot build status includes active campaign/lease/step/queue/slot
counters, worker view (slots/active slots/active leases/unacked results) and
latest campaign id, plan hash, graph digest, verification policy and phase;
`workers.build` reports enablement. Build lifecycle events/metrics use the
existing event bus bridge and Prometheus rendering (`nod_build_*_total`,
`nod_build_active_*`, `nod_build_queue_depth`, `nod_build_total_slots`);
usage counters update `build_bytes_in`/`build_bytes_out` and campaign usage.
CLI plan/sync human output and machine JSON expose the distributed policy,
target statuses, plan hashes and graph digests; catalog/CLI/MCP expose six
build operations (catalog total 60 operations, 59 MCP tools, 30 read-only,
18 streaming including `build_plan`) with schema snapshots; no duplicate
operations are added.

## Tests and VM coverage

- `crates/nod-application/src/gitops_build.rs` tests: `off` parity/no
  registry contact (plan/hash omission), `auto` fallback and typed `required`
  failure, failed build candidate handling, no verification downgrade, plan
  hash sensitivity/binding mismatch, distributed plan in GitOps hash and
  RebuildVerify second-builder requirement.
- `crates/nod-infrastructure/tests/build_distributed_d2.rs`: D2/D3 campaign,
  lease/admission, failover, rebuild verification, federation and catalog plan
  preview tests, plus enforced campaign-retention pruning tests
  (`campaign_retention_prunes_only_expired_terminal_states`,
  `campaign_retention_skips_locked_campaigns`,
  `campaign_retention_runs_automatically_on_new_campaign_creation_only`) covering
  terminal age/boundary/active/missing/future/locked retention, idempotent
  re-run and non-blocking cleanup failure (see the peer specs).
- `crates/nod-infrastructure/tests/build_artifact_transfer.rs`: local Iroh
  generic-artifact graph/opaque-content transfer between nodes.
- `crates/nod-infrastructure/tests/build_store_closure.rs`: store-closure
  build flows with artifacts disabled (multi-output/external/upstream inputs,
  delta materialization, remote RebuildVerify digest comparison without
  import, cached-output verification rules/signed-evidence rebuild, signed
  input-unavailable evidence, builder restart republishing unacked closures,
  retained rebuild acknowledgement keeping builder GC roots/serving
  publications until final ack).
- `crates/nod-infrastructure/tests/build_hardening.rs`,
  `crates/nod-domain/tests/build_hardening_properties.rs` and
  `crates/nod-protocol/tests/build_protocol_hardening.rs`: D4 hardening/
  crash/property/protocol coverage for the same runtime exercised by GitOps
  distributed campaigns.
- `tests/nixos/vm-gitops-distributed.nix` (wired into `nix flake check`,
  five VMs): daemon-managed GitOps distributed campaign over real Nix DAG
  builds across two builders, capability and pull-permit target distribution/
  rollout, offline builder failover, controller restart/resume, explicit-
  opt-in real Nix `RebuildVerify` mismatch refusal without activation,
  deterministic auto-fallback preview/required refusal and policy denial;
  direct-only Iroh, no public relays, no SSH/TCP listener.
- `tests/nixos/vm-gitops-federation.nix` (wired into `nix flake check`, four
  VMs): two federated controller daemons share one builder with explicit
  grants/quotas and no double booking; both real Nix campaigns roll out
  separate targets with builder quota/admission evidence.
- Module/package checks: `module-eval` fixtures assert the builder node
  `nod.node.build` mirror/capability append, distributed GitOps controller
  config, non-participating runtime node and invalid combinations;
  `providers`, `module-eval` and all 13 VM checks make up the 15 flake checks
  listed in [verification-matrix.md](../verification-matrix.md); the optional
  >8 GiB `vm-store-path-heavy` check is under `legacyPackages`.

## Limits

- Deployment scopes remain disjoint; distributed build does not add consensus,
  leader election or shared rollout authority (ADR-078/083).
- Lix CA/dynamic/impure derivations remain unsupported; `RebuildVerify` needs
  explicit adapter/step metadata and an independent eligible second builder
  (ADR-082).
- Campaign GC-root release is best-effort during cleanup; failed releases are
  logged and may require manual cleanup. `[build].campaign_retention_secs` is
  enforced on new campaign creation in `start_campaign` (not resume/load,
  status reads or every tick): terminal `completed`/`failed`/`cancelled`
  campaigns whose `updated_at.or(started_at)` is strictly older than the
  window are deleted under per-campaign locks where configured; active
  phases, recent/at-boundary terminal campaigns, missing/future timestamps,
  the campaign id being created and busy-locked campaigns are retained
  fail-closed; already-deleted documents are ignored; cleanup errors are
  logged via `warn` without blocking the new campaign; there is no periodic
  background pruner.
- Gate note: `nix build .#default` builds the release binary with
  `doCheck = false`; the full test suite runs through
  `cargo test --no-fail-fast --offline`, and `nix flake check` runs the 15
  flake checks (providers, module-eval, 13 VMs including store-path,
  distributed and federation). See [verification-matrix.md](../verification-matrix.md)
  for recorded counts and commands.
