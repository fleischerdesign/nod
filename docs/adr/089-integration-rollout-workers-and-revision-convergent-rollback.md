# ADR-089: Integration Rollout Workers and Revision-Convergent Rollback

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** maintainers
- **Refines:** ADR-088 (integrations and provider protocol v2), ADR-076 (deterministic GitOps plan and hash), ADR-078 (rollout state, authority and resume), ADR-028 (GitOps reconciler)
- **Related:** ADR-030 (reconciliation), ADR-037 (ownership), ADR-047–050 (machine interface, approvals, audit, MCP), ADR-075 (optional GitOps workers)

## Context

ADR-088 introduced the integration declaration, declaration-keyed state, protocol v2 and the split between the daemon integration loop and provider plugin runners. Its §7 deliberately left runtime coupling between integrations and host rollouts, revision-bound execution and convergent rollback to Phase B. In practice:

- integration runs needed to follow verified revisions, not whatever checkout happened to be on disk;
- integrations declared before/after hosts and with dependencies needed deterministic ordering and failure policies;
- several independent integrations had to converge concurrently without blocking sweeps, gates or reload, and without one slow adapter occupying a single active activity slot;
- operators needed rollback to a previous verified declaration and a fleet rollback that converges both hosts and rollout-coupled integrations;
- an Authentik deployment needed an explicit single writer rather than a coordinator loop and an edge bootstrap racing each other;
- NixOS declarations needed package providers on the daemon PATH and file-backed inputs closed over before the unit starts.

## Decision

### 1. Declarations, placement and phases

Integrations accept:

- `failure_policy` (`abort` default, `continue`) — Nix `failurePolicy`;
- `runs_on` (`Option<String>`) — Nix `runsOn`; daemon scheduling and sync rollout graphs include the integration only when the machine hostname matches, while explicit one-shot CLI integration commands ignore placement;
- `depends_on` phase rules — independent integrations cannot declare or be the target of a dependency; within phased integrations a dependency cannot run in a later phase (before-hosts < after-hosts); same-phase dependencies and after-hosts depending on before-hosts are valid; unknown names and cycles remain rejected in Rust and at Nix evaluation;
- `[integrations].max_parallel` — Nix `maxParallel`, default 2, validated 1..=16.

Declaration digests include command, settings, resolved desired state, policy, apply, order, sorted dependencies, failure policy, cadence, timeout, sorted environment variable names, ordered environment-file paths and `runs_on`. They intentionally exclude environment variable values and environment-file contents; secret values are never part of a plan, history or log.

### 2. Revision-pinned concurrent workers

A GitOps daemon loads integration declarations only from a checkout matching the persisted `SyncState.last_verified_rev` (verified under the availability-aware rule of ADR-090: absent intermittent hosts do not hold verification back, while always-on hosts must be reachable fresh-healthy). At startup a mismatch produces no schedulable snapshot; after a verification the snapshot reloads from `flake_path` only when the checkout matches and retries safely otherwise, and an already-loaded snapshot keeps running while a later always-on outage blocks advancing a new verified revision. Reload swaps the snapshot atomically but keeps in-flight runs bound to their original generation; their results update the schedule only when both name and generation still match.

Daemon integration runs live in a dedicated supervisor outside the single active activity slot. Up to `max_parallel` runs execute concurrently, including multiple runs of one adapter, while sweeps, gates and reload remain independent. Pause stops new starts while in-flight work finishes; drain and bounded shutdown abort integration tasks after the grace window and release their locks. Snapshots, events and audit include the pinned revision and deterministic plan hash. Without GitOps the snapshot revision is the deterministic local digest `local:<sha256 prefix>` over the declarations and resolved desired state.

Sync rollout integration nodes always load declarations from the pinned `source_snapshot.source_path` at the rollout revision; they are never read from a moving checkout.

### 3. Rollout-coupled integration nodes

`GitOpsPlan` carries deterministic, name-sorted `integrations` nodes for before-hosts and after-hosts integrations (independent integrations stay off the graph). Each node records name, phase, dependencies, failure policy, revision and declaration digest. The field is omitted when empty so plans without integration nodes keep their existing hashes.

Sync executes before-hosts nodes in topological order before any host activation, then hosts, then after-hosts nodes in topological order. An `abort` failure stops the phase and fails the rollout (before-hosts failures never touch hosts); a `continue` failure remains visible on the node while hosts proceed. `apply=false` nodes fail when changes are planned. Dry-run previews mark nodes `skipped` with `"not applied during preview"` and make no provider calls. Rollout state schema 3 records per-integration state (`pending`, `running`, `succeeded`, `failed`, `skipped`, `rolled_back`), phase, revision, plan hash, failure policy, detail, timestamps and change counts; schema 2 loads with defaults and persists as 3. `nod sync status` and daemon status include node states.

### 4. Per-integration verified declaration history and rollback

A versioned history lives at `<state_dir>/shared/integrations/<name>.revisions.json` (schema 1, atomic, shared `0660` file, bounded to 20 entries). Each entry records revision, verified timestamp and the declaration fields required to re-run it: command, settings, resolved desired state, apply, interval, timeout, order, environment variable names, environment-file paths, policy, dependencies, failure policy and `runs_on`. Credential values and env-file contents are never stored.

The shared integration execution use case records a snapshot only for a successful verified applied run: effective `apply=true`, no refused changes, no failed changes and `verified == desired`. The same revision updates the newest entry; a new revision pushes. Domain, storage and application tests cover the predicate, bounds, conversion and file permissions.

`nod integration rollback NAME` converges on the newest non-active verified declaration:

1. it loads the target snapshot and runs the normal observe/plan/apply machinery with the target's command, settings and desired state, the target's `protect` and `max_deletions` policy unchanged, the current contents of the recorded `env_files`, the per-integration lock, ownership ledger, rollback plan and audit path;
2. on a successful verified apply it updates the plan/ownership records and truncates history so the target revision becomes active, reporting `from_revision`, `to_revision`, `plan_hash` and change counts;
3. a refusal, provider failure or verification failure is a typed error and leaves the history unchanged. Policy refusal never relaxes `max_deletions` on convergence.

The legacy inverse-plan path remains only when no revision history exists (pre-B2 state). It keeps the existing protect behavior, still relaxes the deletion cap because it undoes an already-applied inverse, and is documented as the compatibility fallback rather than the normal rollback mechanism.

### 5. Rollout failure auto-rollback for integrations

When a normal GitOps rollout fails with `abort`, `options.auto_rollback` is true, and integration nodes applied changes in this run, the reconciler converges those nodes back to their previous verified declarations in reverse topological order using the same history/executor and the target snapshot's policy. Successful nodes become `rolled_back`; rollback failures are recorded honestly as `failed` with detail. Skipped and plan-only nodes are not rolled back. With `auto_rollback=false` applied nodes keep their state and both node detail and report error record that rollback was not attempted. The rollout remains `Failed`.

Rollback of integrations is not an atomic transaction with host activation or with the provider API: each node's provider plan/apply is compensated individually in reverse order, and a failure during compensation is reported rather than hidden.

### 6. Verified revision history and `nod sync rollback`

`SyncState` schema 3 adds a bounded `verified_history: Vec<String>` (oldest first, limit 20). A newly verified revision pushes a new entry; re-verifying the newest revision updates without duplicating it; explicit rollback pops newer entries. Schema 2 state files load with defaults, seed history from `last_verified_rev` when present, and save as schema 3. `nod sync status` exposes the history.

`nod sync rollback` (catalog/MCP `sync_rollback`, destructive, required scope, plan binding/approval/policy/audit like `sync_apply`) targets the previous verified revision. With `--dry-run` it returns the deterministic rollback plan and hash without mutating state; `--plan-hash` and `--approval-id` bind a reviewed plan like `sync apply`. Apply fails closed when fewer than two verified revisions exist, when the target commit is unavailable, or when signature policy rejects it.

The rollback cycle:

- resolves the target source snapshot from Git at that revision (without moving the checkout) and runs the same pinned-revision graph: before-hosts integration nodes from the target snapshot, target host closures, after-hosts integration nodes;
- allows downgrade for this explicit rollback and computes a new authority epoch/plan hash honestly for the target revision;
- on verified success (same availability-aware predicate as ADR-090) sets the target as applied/verified, pops newer verified history, and records the state and audit as rollback; on any pre-deployment refusal or failure the verified history is unchanged. A successful-but-unverified cycle does not pop verified history;
- does not move the local branch checkout; a subsequent normal reconcile still tracks the remote head and may redeploy it. Operators who want a durable fleet rollback should also revert the upstream revision or narrow the rollout scope.

### 7. Single-writer Authentik bootstrap and NixOS placement

The NixOS fleet module continues to resolve package providers through `lib.getExe` (`meta.mainProgram`) and adds provider packages to `nod-daemon`'s PATH. File-backed desired paths and `environmentFiles` are checked in the unit `preStart` and interpolated so their store context is part of the unit closure.

The deployment migration uses `services.nod.integrations` with provider packages and per-integration `environmentFiles`; the coordinator's daemon no longer receives integration secrets through its own systemd environment. The Authentik declaration carries `runsOn = "cld-edge-01"`, so the coordinator daemon and rollout skip it. On `cld-edge-01`, `authentik-provider-directory.service` is the only writer: it renders an integrations-v2 TOML file from the projected fleet declaration (`flake.nod.integrations.authentik`), runs `nod integration apply authentik --config ... --state-dir /var/lib/nod` after the credential bootstrap and before the blueprint apply unit, and a 300-second timer re-runs the same unit/lock/state for drift convergence. The edge policy grants root only the required `integration_plan`/`integration_apply`/`integration_rollback` CLI capabilities.

Running the module's generated `providerConfig` uses the single fleet declaration; no hand-maintained second copy of settings/desired/env/policy exists. The edge unit's SOPS `EnvironmentFile` supplies the allowlisted environment names to the CLI process, while the provider child still receives only those names.

## Consequences

- Integration declarations, plan hashes, rollout state and audit are revision-bound and auditable; secret values stay outside plans and history.
- Integration rollback converges declarations with the same policy machinery as apply, while hosts converge through the GitOps graph; neither claims distributed atomicity across provider APIs and host generations.
- Rollout failure compensation is visible per node and bounded by the retained history (20 verified declarations; a target older than the bound is unavailable).
- `nod sync rollback` is explicit and plan/approval-bound; it is not a background rollback of the upstream branch and does not rewrite git history.
- NixOS fleet declarations can use packages and host placement directly, and the Authentik bootstrap has one owner.
- Schema 2 sync state and rollout state load with defaults and upgrade on save; schema 1 rollout state remains rejected.

## Honest limits

- No distributed 2PC/consensus connects provider APIs, host activation and Git state. Partial provider failure or host failure is reported as failed/rolled_back per node and never silently treated as verified.
- Automatic integration rollback only reverts nodes that actually applied changes in the failed rollout run; nodes applied by an earlier run or left plan-only are not touched.
- Sync rollback does not move the local branch or rewrite history; the next normal cycle still follows the remote branch head.
- Credentials are read at execution time; deleting or rotating an env file/secret can make an older verified declaration un-runnable until the credential is restored.
- Per-integration revision history is local to the state directory of the host that applied it. It is not replicated between hosts; a different writer host with an empty history cannot converge on a declaration it never applied.
- The legacy inverse-plan fallback relaxes `max_deletions` (protect still applies) because it undoes an already-applied inverse; it exists only for pre-B2 state and is not used once verified history exists.
- Authentik provider writes have no conditional per-object API transaction (ADR-088 §4); the single-writer unit/lock avoids competing nod writers, not concurrent UI or API edits.
- The nod package and fleet module still use the current release tag until the deployment bump; the committed nixfiles migration is validated against the B2 nod tree locally and must be released/deployed together.
