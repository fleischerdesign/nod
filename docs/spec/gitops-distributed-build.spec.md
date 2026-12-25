# GitOps Distributed Build Integration (D3)

Status: implemented by Phase D3. Related: ADR-077, ADR-078, ADR-080,
ADR-081, [distributed-build-core.spec.md](distributed-build-core.spec.md).

## Configuration

`GitOpsBuildConfig` (`[gitops.build]`, module
`nod.node.gitops.build`) adds:

- `distributed`: `off` (default) | `auto` | `required`.
- `verification`: `trusted-builder` (default) | `content-addressed` |
  `rebuild-verify`.

Validation fails closed:

- `distributed = off` with a non-default `verification` is rejected as a
  no-op/contradictory configuration.
- `distributed = auto|required` requires a non-empty `[build].adapters`
  (and a runtime adapter registry at plan/apply time).
- An `auto` fallback to the existing single-builder closure path is only
  selected when verification is `trusted-builder`; a stronger verification
  policy never silently downgrades, and `RebuildVerify`/`ContentAddressed`
  unsupported/missing policy/candidate failures stay typed.

## Plan and plan hash

Planning (`nod plan`, `fleet_plan`, `sync --plan/--dry-run`, daemon sweep
preview) evaluates the pinned source snapshot for each planned target and
builds a deterministic `BuildPlan` without invoking an executor/verifier or
activating anything. GitOps candidates are derived from pool/target selectors
against inventory builder nodes advertising `build.execute`, artifacts,
`store.serve`, the configured adapter and declared platforms/features/slots.
Trusted-builder mode requires explicit trust of builder node ids; stronger
modes set `allow_untrusted_verified_builders`.

When enabled, `GitOpsPlan.distributed_build` carries the mode, verification
policy and per-target (`host`, `closure_attr`, status `distributed|fallback`,
full `BuildPlan` or bounded fallback reason). The nested plan carries graph
digest, build plan hash, verification policy, normalized pool selectors,
ordered candidates, trust policy, authority and limits. Because the GitOps
plan hash covers this field, changing source/graph/adapter/pool/candidates/
verification invalidates approvals and requires a new plan. When disabled,
`distributed_build` is omitted from serialization and the GitOps plan/hash is
byte-for-byte compatible with the existing `off` path.

## Apply and distribution

`sync_apply` and `deploy_apply`:

1. verify policy/approval against the computed composite GitOps plan hash
   before any build, transfer or activation;
2. recompute the distributed summary and verify every target plan/fallback
   decision still matches the approved summary (`build.plan_mismatch`);
3. run each `distributed` target through the daemon-shared
   `BuildCampaignCoordinator` (or an ephemeral CLI coordinator when no daemon
   coordinator is bound), resuming a persisted incomplete campaign under the
   same authority/epoch; `fallback` targets keep the existing G2 placement
   path;
4. convert the completed campaign's verified target output into a
   `RealizedClosure` with builder node id and artifact manifest/source
   provenance, then feed the existing G2/G3 target distribution, pull-permit
   permit, trust verification and rollout paths unchanged.

Build/distribution failures are pre-activation failures: the target fails and
no activation/rollback occurs on untouched targets. Final closures are served
from the final builder artifact source (or the executor's imported store) with
the existing `store.serve`/`store.pull` and pull-permit flows.

Pull-mode builders additionally run a daemon claim loop for configured
coordinator peers (`[build].pull_mode`, peers/coordinator grants) when policy
authorizes their claims.

## Daemon and observability

The daemon binds one shared coordinator to the protocol server (composite
handler routes lease/cancel/ack to the builder worker and claim/progress/
result to the coordinator), so builder result messages arrive on the same
campaign runtime that GitOps sweeps drive. Build stages share the build
artifacts/registry wired with the daemon artifact service, using
`RemoteBuildArtifactTransfer` to serve graph/external-input artifacts and pull
builder outputs over Iroh blobs.

Daemon snapshot build status includes active campaign/lease/step/queue
counters and latest campaign id, plan hash, graph digest, verification policy
and phase; build lifecycle events/metrics continue to use the existing event
bus bridge, and usage counters update `build_bytes_in`/`build_bytes_out`.
CLI plan/sync human output and machine JSON expose the distributed policy,
target statuses, plan hashes and graph digests; catalog/CLI/MCP operation
counts remain unchanged (no duplicate operations).

## Tests and VM coverage

- `crates/nod-application/src/gitops_build.rs` tests: `off` parity/no
  registry contact, `auto` fallback, typed `required` failure, no
  verification downgrade, plan hash sensitivity/binding mismatch, RebuildVerify
  second-builder requirement.
- `tests/nixos/vm-gitops-distributed.nix` (wired into `nix flake check`):
  daemon-managed GitOps distributed campaign over real Nix DAG builds across
  two builders, capability and pull-permit target distribution/rollout,
  offline builder failover, controller restart/resume, explicit-opt-in real
  Nix `RebuildVerify` mismatch refusal without activation, deterministic
  auto-fallback preview/required refusal and policy denial; direct-only Iroh,
  no public relays, no SSH/TCP listener.
- `tests/nixos/vm-gitops-federation.nix` (wired into `nix flake check`): two
  federated controller daemons share one builder with explicit grants/quotas
  and no double booking.
- Local Iroh graph artifact transfer: `build_artifact_transfer.rs`.
