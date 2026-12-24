# Specification: GitOps Reconciler and Interactive Watch Mode (`nod watch`, `nod sync`, `nod daemon`)

## Status
Approved (ADR-022)

## Motivation
Provide developers with live change previews (`nod watch`) and automated pull-based GitOps synchronization (`nod sync` / `nod daemon`).

## Acceptance Criteria

### AC1: Live Watch Mode (`nod watch`)
- `nod watch [TARGET]` must watch the flake directory for file modifications (`.nix`, `.toml`).
- On modification, it must re-evaluate the configuration and display the generated plan and diff.
- It must not crash on evaluation errors and keep watching.

### AC2: GitOps Reconciler (`nod sync` / `nod daemon`)
- `nod sync` must fetch the latest commits from upstream Git remote.
- When new commits are detected, it must resolve every reachable target's declared closure in one batched, build-free evaluation and compare the declared output with the live closure.
- It must build only the hosts that drifted, realizing all closures of one builder group in one invocation (one local Nix batch or one batched `exec.build` capability call) before the first activation.
- It must pin one immutable source snapshot (revision plus store source path/digest from flake metadata, falling back to the checkout path) and use it for resolution, build and transfer; a rollout never mixes revisions.
- Inspection, `nod sync status --drift`, `nod sync --dry-run` and `nod sync --plan` must never build or activate; preview renders the deterministic GitOps plan (source, targets, build groups/candidates, distribution, waves, authority and `plan_hash`).
- A rollout lists every changed target in the plan with its ordered build candidates, distribution source/trust path and wave; preview `--json` emits the full plan and approval `plan_hash` binds to this GitOps plan hash before any build or activation.
- Build placement must honor, per host, an explicit `--builder` where the command offers it, then `.nod.toml` `build_host`, then the flake `config.nod.build.buildHost`, then `[gitops.build].pool` selectors (exact host, `tag:`, `role:`, `local`, `target`; eligible pool builders advertise `exec.build` and, for remote export, artifacts plus `store.serve`), balanced deterministically across builders with ordered fallbacks, then the target's own `exec.build` when advertised, then a local build. `[gitops.build]` controls `allow_self_build`, `allow_local_fallback` and `max_parallel` (default 4).
- A failed builder candidate retries only the failed targets on the next ordered candidate; already realized closures are never rebuilt. Remote builders receive the pinned source path (provisioned through the artifact plane with trust checks) and results are verified against the builder node identity, the declared output path and signed artifact metadata.
- Distribution happens before activation: a closure already on the builder/target is reused, a target trusting the builder pulls directly through `store.pull` using the builder artifact ticket/manifest, otherwise the executor pulls the builder artifact and serves it to the trusting target, and a missing trust path fails the target with a typed capability/trust error before activation. Build/distribution failures never trigger activation rollback.
- If the build succeeds for a host, it activates the configuration and performs health verification with auto-rollback on activation or verification failure.
- A per-host resolve or build failure is reported as that host's `Failed`; it must not abort the rest of the fleet unless `--fail-fast` is given. A failure before activation must not roll back an untouched host.
- Build placement must honor, per host, `--builder` where the command offers it, then `.nod.toml` `build_host`, then the flake `config.nod.build.buildHost`, then the configured build pool (ordered candidates with deterministic round-robin primary and fallbacks), then the target's own `exec.build` when advertised, then a local build when `allow_local_fallback` is set.
- Preview resolves closures without building; apply verifies the GitOps `plan_hash` before building or activating and realizes closures from the pinned source snapshot.
- `--once` must perform a single reconciliation run and exit.
- `nod daemon` must run continuous reconciliation at the configured interval and use the same placement and failure policy as `nod sync`.

### AC3: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
