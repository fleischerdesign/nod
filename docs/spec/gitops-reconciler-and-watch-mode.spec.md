# Specification: GitOps Reconciler and Interactive Watch Mode (`nod watch`, `nod sync`, `nod daemon`)

## Status
Approved (ADR-022, refined by ADR-028 and GitOps 2.0 ADRs 075–079)

This specification retains the `nod watch` and core pull-reconciler contract.
The GitOps 2.0 contract is split into authoritative Gherkin specs to avoid
duplication:

- [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md) —
  unified runtime/optional workers, `[gitops]` config, module split,
  ownership derivation, status/control and the deterministic `GitOpsPlan`,
  source pinning and plan hash (ADR-075/076).
- [gitops-builder-placement-and-distribution.spec.md](gitops-builder-placement-and-distribution.spec.md)
  — builder pool placement, fan-out, source provisioning and store-closure
  distribution (ADR-077/084).
- [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md)
  — rollout state/resume, changed-plan/corrupt-state handling, authority
  epochs, federation and cross-scope validation (ADR-078).
- [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md) — signed
  `gitops-permit-v2` pull permits, target worker and coordinator flow
  (ADR-079/084).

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
- It must pin one immutable source snapshot (revision plus store source path/digest from flake metadata, falling back to the checkout path; path flakes get a deterministic non-empty fallback revision) and use it for resolution, build and transfer; a rollout never mixes revisions.
- Inspection, `nod sync status --drift`, `nod sync --dry-run` and `nod sync --plan` must never build, activate or mutate rollout state; preview renders the deterministic `GitOpsPlan` (source, targets, build groups/candidates, distribution, waves, authority and `plan_hash`) and refuses a behind checkout without integrating it.
- A rollout lists every changed target in the plan with its ordered build candidates, distribution source/trust path and wave; preview `--json` emits the full plan and approval `plan_hash` binds to this GitOps plan hash before any build or activation (ADRs 076–077).
- Build placement, pool fan-out/fallback, source provisioning and distribution follow [gitops-builder-placement-and-distribution.spec.md](gitops-builder-placement-and-distribution.spec.md).
- Rollout state/resume, changed-plan refusal, corrupt-state reset, federation/cross-scope validation and authority epochs follow [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md); pull-executed targets follow [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md).
- If the build succeeds for a host, it activates the configuration and performs health verification with auto-rollback on activation or verification failure.
- A per-host resolve or build failure is reported as that host's `Failed`; it must not abort the rest of the fleet unless `--fail-fast` is given. A failure before activation must not roll back an untouched host.
- `--once` must perform a single reconciliation run and exit.
- `nod daemon` is the node runtime with an optional GitOps worker (ADR-075): with a GitOps scope (node config or CLI) it runs continuous reconciliation at the configured interval using the same placement, distribution and failure policy as `nod sync`; without one it runs runtime-only (or only configured provider/pull workers).

### AC3: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
