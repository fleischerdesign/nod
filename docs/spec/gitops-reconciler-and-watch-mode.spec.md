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
- Inspection, `nod sync status --drift`, and `nod sync --dry-run` must never build, except that `--plan` may realize the executing host's closure to report `dry-activate` unit detail.
- If the build succeeds for a host, it activates the configuration and performs health verification with auto-rollback on activation or verification failure.
- A per-host resolve or build failure is reported as that host's `Failed`; it must not abort the rest of the fleet unless `--fail-fast` is given. A failure before activation must not roll back an untouched host.
- Build placement must honor, per host, `--builder` where the command offers it, then `.nod.toml` `build_host`, then the flake `config.nod.build.buildHost`, then the target's own `exec.build` when advertised, then a local build.
- `--once` must perform a single reconciliation run and exit.
- `nod daemon` must run continuous reconciliation at the configured interval and use the same placement and failure policy as `nod sync`.

### AC3: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
