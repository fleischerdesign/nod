# ADR-075: Unified Node Runtime with Optional GitOps Workers

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-028 (GitOps reconciler semantics), ADR-048 (daemon runtime and control protocol), ADR-050 (fleet ownership and deployment locks), ADR-052 (enforceable daemon ownership), ADR-063 (capability model and unified node runtime)
- **Related:** ADR-067 (SSH-free execution), ADR-068 (remote trust and authority), ADR-076 (deterministic plan and hash), ADR-077 (builder pool and distribution), ADR-078 (rollout state and federation), ADR-079 (pull permits), [gitops-v2-model-and-plan.spec.md](../spec/gitops-v2-model-and-plan.spec.md), [daemon-control.spec.md](../spec/daemon-control.spec.md), [daemon-ownership.spec.md](../spec/daemon-ownership.spec.md), [configuration reference](../reference/configuration.md)


> **Amended 2026-12-27 (ADR-084):** runtime startup also starts the core
> store-path distribution service when `[store.serve].enabled` is set
> (independent of cache/artifacts), reloads `published.json`, and runs
> periodic maintenance at `[store.staging].cleanup_interval_secs`; enabled
> pull requires `[authority]`, node identity + enabled Iroh, `store.pull`,
> `desired.gitops` and local capabilities, not `[artifacts]`.
> `RuntimeSnapshot.metrics.store_distribution` joins JSON metrics; `[store]`
> is the core distribution config.

## Context

The Iroh migration made every managed node a capability-bearing node runtime,
but the daemon was still a GitOps reconciler first: `nod daemon` always
acquired the GitOps writer lock, ran ownership preflight, required a flake
checkout and scope, and rendered its configuration from `options.nod.daemon`
sync flags. A node that only served capabilities, artifacts, cache, providers
or the pull executor could not run `nod daemon` without pretending to be a
GitOps coordinator.

The strict `NodeConfig` already carried a `[gitops]` section and the
`desired.gitops` capability existed, but neither was wired: the module rendered
GitOps flags onto the unit instead of node configuration, and `[providers]`
reconciliation was coupled to the GitOps loop. The node ownership checks also
treated every daemon as a potential GitOps writer and duplicated scope fields
between `DaemonEndpointConfig` and node config.

GitOps 2.0 needed one runtime with independently configured optional workers, a
strict node-config contract shared with the NixOS module, and locks/status/
control semantics that do not assume GitOps exists.

## Decision

### 1. `nod daemon` is the node runtime first

`nod daemon` always starts the node runtime:

- state layout preparation, private/shared permissions, runtime lock, UDS
  control socket, event journal/bus/broadcast, audit store, policy/approvals,
  agent credentials and operation journal;
- identity/enrollment/revocation setup and remote security wiring;
- transports (`[transport.iroh]`, optional `[transport.tls_fallback]`), node
  protocol server, core store-path distribution (when `[store.serve].enabled`
  or a store capability is enabled), generic artifact service (`[artifacts]
  enabled`), namespace cache (`[cache] enabled`) and provider capability
  runners;
- the local capability handler and execution router used by capabilities,
  approval/control methods and workers.

Workers are optional and each is independently enabled by node config or CLI:

| Worker | Enabled by | Needs |
|---|---|---|
| GitOps coordinator (`workers.gitops`) | `[gitops]` with a non-empty scope (`targets`/`all`/`tag`/`role`), or a CLI sync scope | flake path, git checkout, declared matching GitOps scope, `desired.gitops` capability |
| Integration reconciliation loop (`workers.integrations`) | `[integrations].reconcile = true` or `nod daemon --reconcile-integrations` | flake path or `--config` file declarations |
| Pull permit executor (`workers.pull`) | `[gitops.pull].enabled = true` | `[authority]`, `desired.gitops`, `store.pull`/store trust and the local capabilities a permit action needs (no artifacts requirement) |
| Existing autonomous workers | cache scrub, audit forwarding, provider runners, future coordinator worker | their own node-config sections |

A node with `[gitops]` configured only with `pull.enabled = true` is a valid
pull-only target: it has no coordinator scope, no flake requirement, no sync
lock and no ownership preflight. Absence of every optional worker leaves a
fully functional runtime-only node that serves capabilities, store-path
distribution, cache, optional artifacts and control.

### 2. Strict GitOps configuration and normalization

`NodeConfig.gitops` is strict (`deny_unknown_fields`) and validated at load:

- `remote` (default `origin`), `branch` (default `main`), optional absolute
  `flake_path`, `interval_secs` (>= 15, default 60), `gate_interval_secs`
  (0 or >= 5, default 15), `offline_backoff_secs` (>= 1, default 60),
  `offline_backoff_max_secs` (>= initial, default 1800), `gone_after_secs`
  (default 86400), `jitter_percent` (0..=50, default 10).
- Scope selectors `targets` (unique non-empty names/globs), `all`, `tag`,
  `role`. `all = true` and `targets` are mutually exclusive; `targets` must
  not mix `"all"` with explicit targets; `targets = ["all"]` normalizes to
  `all = true` with an empty target list. `tag`/`role` without `targets`/`all`
  is a valid scope over all discovered hosts. `scope_summary()` is the
  canonical normalized form used by ownership, plans and state equality.
- Rollout fields `strategy` (`all`|`canary`|`batch`, default `batch`),
  `batch_size` (>= 1, default 1), `concurrency` (>= 1, default 4), `fail_fast`
  (false), `auto_rollback` (true), `canary_hold_secs` (0),
  `require_canary_healthy` (false), `allow_downgrade` (false),
  `require_signature` (false), `last_hosts`.
- `[gitops.build]` (`pool`, `allow_self_build` default true,
  `allow_local_fallback` default true, `max_parallel` default 4) with pool
  selectors limited to exact host, `tag:<tag>`, `role:<role>`, `local` and
  `target` (no globs, no empty selector values, no duplicates).
- `[gitops.pull]` (`enabled` default false, `actions` default `["switch"]`,
  non-empty unique subset of `switch`|`test`|`boot`|`rollback`).

A GitOps scope or enabled pull requires `desired.gitops` in
`[capabilities].enabled`; enabled pull also requires `[authority]`,
node identity/Iroh transport, `store.pull`, `exec.health`, `exec.status`,
`exec.activate` when any non-rollback action is allowed and `exec.rollback`
when rollback is allowed; `[artifacts]` is not required. A `[gitops]` section with neither a scope nor
enabled pull is a configuration error; the module and runtime both fail
closed. Manual node configuration must state `desired.gitops` explicitly; the
NixOS module appends it when `node.gitops` is set.

### 3. CLI/config precedence and locks

- `nod daemon --node-config PATH` reads `[gitops]` and `[providers]` from the
  strict node config (defaults: `NOD_NODE_CONFIG`, else `/etc/nod/node.toml`
  when present, else defaults). Without a GitOps scope/config it runs
  runtime-only.
- Explicit CLI sync flags (`--remote`, `--branch`, `--target`, `--all`,
  `--tag`, `--role`, cadence/rollout/build overrides including `--builder`)
  override node-config `[gitops]` values for that invocation; unset CLI values
  fall back to node config and then compiled defaults. Clap fields are
  optional so defaults do not mask node config. `nod sync --once`/`--plan`/
  `--dry-run`/`pull-status` and `nod daemon` share this overlay.
- `nod daemon` with a CLI scope and no node-config scope runs a manual GitOps
  worker, but ownership preflight validates the effective scope against the
  host's declared `node.gitops` scope and refuses an undeclared or mismatched
  self host.
- Two locks are distinct: `shared/runtime.lock` is held by any `nod daemon`
  runtime instance; `shared/sync.lock` is held only by GitOps workers and
  one-shot apply/sync operations. A runtime-only daemon therefore does not
  block `nod sync --once`, while two runtimes on one state directory/identity/
  socket are refused. Legacy root-level state files remain rejected.

### 4. Lifecycle, status, control and events without GitOps

- Without a GitOps worker, startup skips ownership preflight, local
  self-check, gate/sweep scheduling and the GitOps lock; it still initializes
  security/transports/store-path/artifacts/cache/protocol, starts the pull worker or
  integration loop when configured, sets lifecycle `running` and emits
  `daemon_started`. `nod daemon` starts without a flake path when no worker
  needs one; GitOps or integration workers fail closed with a typed configuration
  error when their required flake/config path is absent.
- `RuntimeSnapshot` makes GitOps fields optional (`schedule`, `scope`, `repo`,
  `branch`, `flake_path`, `last_cycle`, `last_gate`) and adds
  `workers { gitops, integrations, pull, build }`, an optional `rollout` summary,
  optional `pull`/`build` snapshots and `metrics.store_distribution` (JSON).
  `RuntimeMetrics` adds pull-permit, rollout and build counters (see
  ADR-078/079 and ADR-084).
- `daemon_trigger`: starts a sweep when GitOps is enabled (or queues it behind
  the active activity); when only integration reconciliation is enabled, starts an
  integration pass (or returns a configuration error if no integrations are
  declared); with no worker it returns `invalid_input`.
- `daemon_reload` reloads integrations/policy fail-closed; runtime, GitOps scope,
  identity and transport changes require a restart (SIGHUP keeps deferred
  reload semantics). `pause`/`resume` govern GitOps sweeps and integration
  schedules; pull permits keep their own authority/expiry/policy. `drain` and
  SIGTERM/SIGINT finish the active activity, flush the journal, shut workers
  down, remove the socket and release locks.
- New events: `gitops_permit_sent`, `gitops_permit_accepted`,
  `gitops_permit_rejected`, `gitops_permit_executed`, `rollout_resumed` and
  `rollout_reset` (ADR-078/079), with matching metrics counters.

### 5. Integration reconciliation loop

`[integrations].reconcile` (default false) plus the CLI override
`--reconcile-integrations` starts the integration loop independently of GitOps. It
loads integration declarations from flake `nod` output or a `--config` file,
fails closed when neither path is available, and keeps its schedules, reload,
pause, event/audit and status semantics. The first-time integration ownership
bug is fixed: default/loaded ownership records carry the declared integration
name before the first persist, instead of the empty-name default that failed
with `invalid integration name`. Integration-only hosts therefore run without a
GitOps scope or worker.

### 6. NixOS module split and ownership derivation

`options.nod.daemon` holds runtime service/process settings only (`enable`,
`package`, `socket`, `stateDir`, optional `flakePath`, `configFile`,
`policyFile`, `eventNotify`, `environmentFiles`, `user`, `group`,
`timeoutStopSec`, `extraArgs`). GitOps settings move to
`options.nod.node.gitops` (1:1 with `NodeConfig.gitops`) and integration loop
reconciliation to `options.nod.node.integrations.reconcile`. Assertions require
`package` when enabled, `node.state.root == daemon.stateDir`, a flake path for
a GitOps scope (from `node.gitops.flakePath` or `daemon.flakePath`), a scope
or enabled pull whenever `node.gitops` is set, `node.authority` for enabled
pull and a flake/config path for the integration loop. The unit ExecStart is
`nod daemon --node-config /etc/nod/node.toml [--socket ... --state-dir ... --flake ... --config ... --policy ... --event-notify ...]`
plus `extraArgs`; no GitOps sync/selection flags are emitted. The module
appends `desired.gitops` to rendered capabilities when `node.gitops` is set
and installs `/etc/nod/node.toml` (0644) and the optional system policy
(0644).

Ownership declarations derive from each discovered host's
`host.nod_config.node.gitops.scope_summary()` (present = GitOps coordinator;
absent = runtime/builder/pull/cache node). `DaemonEndpointConfig` keeps only
runtime endpoint metadata (`enable`, `socket`). `daemon_ownership` lists all
runtime endpoints with optional normalized scope and reports conservative
overlap conflicts only among enabled GitOps declarations; runtime-only hosts
never participate. Startup preflight runs only for a local GitOps worker:
self must declare an equal normalized scope (`ownership.scope_mismatch`
otherwise) and may not conservatively overlap another enabled declared GitOps
scope (`ownership.overlap` with sorted conflicting host names). Both are
refused (exit 3), emit `daemon_stopped` and never `daemon_started`, and clean
up socket/journal/locks.

## Consequences

- Runtime-only, builder, cache, pull-target and integration-only nodes run the
  same `nod daemon` binary without a flake checkout, GitOps scope or writer
  lock; GitOps is an explicit optional worker.
- Node configuration is the single runtime source for GitOps/integration
  settings; CLI flags are scoped per invocation and override without masking
  config defaults. The module no longer duplicates GitOps configuration in
  unit arguments.
- Ownership is enforced exactly where single-writer semantics apply: GitOps
  scopes only. Runtime-only hosts cannot cause false overlap refusals, and an
  undeclared self GitOps worker fails closed.
- Status/control remain truthful on nodes without GitOps: fields are optional,
  workers are explicit, and trigger/reload/pause/drain have defined behavior.
- The integration loop is usable without GitOps and fresh integration creation works
  without a preexisting ownership file.

## Rejected alternatives

- **Keep `nod daemon` GitOps-only and add a second binary/mode for
  runtime-only nodes** — breaks the one-binary/one-runtime invariant and
  duplicates lifecycle/control/security wiring.
- **Keep GitOps flags as module-rendered unit arguments** — creates two
  configuration sources and hides which worker a node runs; strict
  `NodeConfig.gitops` is the contract.
- **Use one lock for runtime and GitOps** — a runtime-only daemon would block
  one-shot `nod sync --once`; the runtime instance lock and the GitOps writer
  lock protect different invariants.
- **Treat every daemon as a GitOps owner** — runtime-only and pull-only nodes
  have no writer scope and must not fail ownership preflight or appear as
  conflicts.
- **Couple integration reconciliation to the GitOps loop** — integration-only hosts
  need integration runners without a GitOps scope or checkout.
- **Allow a `[gitops]` section with no scope and no pull** — a silently inert
  section hides a configuration mistake; strict validation fails closed.

## Implementation

`nod-domain/src/{node_config,daemon_ownership,watch,sync,control,event}.rs`,
`nod-application/src/{operations/daemon.rs,operations/sync.rs}`, `nod-node/src/
daemon/{runtime.rs,ownership.rs,event_bus.rs}`, `nod-infrastructure/src/state/
{runtime_lock,json_sync_state}.rs`, `src/commands/{daemon.rs,sync.rs}`,
`src/config/options.rs`, `src/main.rs`, `modules/nixos/default.nix`, the
`module-eval` fixtures in `flake.nix`, and daemon/runtime/ownership/CLI tests.
See [gitops-v2-model-and-plan.spec.md](../spec/gitops-v2-model-and-plan.spec.md),
[daemon-control.spec.md](../spec/daemon-control.spec.md) and
[daemon-ownership.spec.md](../spec/daemon-ownership.spec.md).
