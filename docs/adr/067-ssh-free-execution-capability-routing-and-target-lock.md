# ADR-067: SSH-Free Execution, Capability Routing and Target Lock

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-003 (deployment state machine), ADR-005 (fleet concurrency), ADR-026 (universal target activation — historical), ADR-028 (GitOps reconciler), ADR-029 (health verdicts), ADR-050 (deployment locks)
- **Related:** ADR-063 (capability model), ADR-064 (node protocol), ADR-065 (Iroh transport), ADR-066 (artifacts), [ssh-free-execution-and-routing.spec.md](../spec/ssh-free-execution-and-routing.spec.md)


> **Amended 2026-12-27 (ADR-084):** `exec.build` batch/single results carry
> `StoreClosureRef`/store closure metadata (not artifact manifests);
> `store.pull`/`store.serve` transfer Nix store closures path-by-path via core
> store-path distribution (`store-path-v1`) and `store` capabilities use
> `[store.trust]`/peer `store_serve` grants. The generic artifact plane remains
> for opaque content only. Target lock/capability routing/deploy semantics are
> unchanged.
>
> **Amended 2026-12-28 (ADR-085):** root/systemd local activation and rollback
> use a detached transient unit and durable `/run/nod/activation.json` record;
> the wrapper owns `/run/nod/deploy.lock` for the whole switch, writes its exit
> status separately from the lock, and is reconciled after daemon restarts
> (`exec.status` kind `activation`). `systemd-run --wait` in the daemon cgroup
> is retired for the detached path; the direct privileged/sudo wrapper remains
> the fallback when detached activation is unavailable. Rollback selects the
> previous generation numerically and is itself restart-safe/idempotent.

## Context

The pre-Iroh engine executed remote deployments through `SshCliDeployer`,
SSH health/store adapters and a remote script path, copied closures with
`nix copy --to ssh://`, fetched Git over SSH and offered `nod ssh`/`nod repl`.
Those paths vanished with the SSH removal. I5 delivered SSH-free local
capabilities on every node, a capability-aware router in the engine, a
target-side lock as the final serialization point, and an optional argv-only
command capability for the operator replacement of `nod exec`.

## Decision

### 1. Local node capabilities

A node runtime executes local capability handlers through
`CapabilityExecutorPort`; no SSH shell/script path exists:

- `exec.eval` evaluates an expression in a host's flake context via the local
  evaluator; `exec.build` builds `system.build.toplevel` locally (with timeout,
  progress, optional store closure publication for serving).
- `exec.activate` runs the local deployer action (`switch`/`test`/`boot`/
  `reboot`) on a closure; `exec.rollback` rolls back one generation;
  `exec.health` observes local health; `exec.probe` checks reachability;
  `exec.status` serves status/current closure/info; `exec.generations` lists
  generations; `exec.store` runs store maintenance (`collect_garbage`,
  `copy_closure`, `optimize_store`, `push_cache`); `exec.events` reads the
  local journal.
- `git.sync` and `source.import` use local `git` with
  `GIT_ALLOW_PROTOCOL=file:http:https` (no Git-over-SSH), verifying bundle
  refs/commit/tree, expected commits, dirty-worktree refusal and atomic
  checkout; source delivery is a local repository or verified bundle/snapshot.
- `provider.run` executes declared provider operations locally with the
  configured command/settings/env, preserving provider protocol semantics,
  approvals/audit and scoping.
- `store.pull`/`store.serve` are path-wise store-closure distribution
  capabilities (ADR-084); `cache.serve`/generic artifact integration follows
  ADR-066; `exec.build` returns store closure refs for Nix outputs.
- Every capability handler checks that the capability is advertised/effective
  and evaluates policy/approval context when the daemon enforces them; embedded
  single-shot CLI retains local OS-user authority but still supports the same
  ports.

### 2. Optional `exec.command`

`exec.command` is an optional, argv-only local command capability:

- Disabled by default (`[exec.command] enabled = false`); enabling requires
  the capability to be configured and present; it requires the `exec.command`
  feature precondition in the effective capability set.
- It executes an argv vector directly (no shell quoting, no PTY/stdin, no
  interactive session), with a timeout (`exec.command.timeout_secs` default 60
  in the handler), bounded output capture, non-zero exit reported as result
  fields (`exit_code`, `stdout`, `stderr`, `success`, `duration_ms`), and
  policy/approval enforcement (`exec.command` capability; optional
  `approval_id` argument) plus audit (`AuditOperation::command()`).
- `nod exec [TARGET/GLOB] [--tag] [--role] [--all] [--concurrency] [--fail-fast]
  [--approval-id] -- <argv...>` invokes it through the execution router. It
  is CLI-only, not a catalog operation and never an MCP tool. The CLI leaf is
  policy-classified as `cli_exec` (ADR-062). There is no `nod ssh`/`repl` and
  no interactive shell.

### 3. Capability routing

`application::execution::ExecutionRouter` implements `DeployerPort`,
`StorePort` and capability invocation:

- For the local host it calls the local capability executor; for a remote host
  it requires a peer node id/endpoint (typed `transport.unavailable`), checks
  declared `expected_capabilities` against the requested capability, then
  sends the signed `OperationRequest` via `RemoteNodePort` (Iroh or configured
  TLS fallback). Typed errors cover `capability.unavailable`,
  `capability.version_mismatch`, `capability.precondition`,
  `transport.unavailable`; there is no silent downgrade to a weaker executor
  or SSH fallback.
- `DeployerPort` maps `check_reachability` to `exec.probe`, `current_closure`
  to `exec.status` (`current_closure` kind), `deploy_and_activate` to
  ordered store-closure distribution (`store.serve`/`store.pull` with closure
  digest verification) when available then `exec.activate` (parsing the health
  verdict), `rollback` to `exec.rollback`, `observe_health` to `exec.health`,
  `reboot` to `exec.activate` action `reboot`.
- `build_toplevel_for` uses the selected builder host's `exec.build` when
  remote, a remote target's own `exec.build` when it advertises it, or builds
  locally and transfers the closure through core store-path distribution
  (`store-path-v1`, ADR-084). `StorePort` methods route to `exec.store`
  actions.
- The request carries the local actor chain and optionally plan hash/approval
  assertion/deadline; the remote node verifies signature/policy/approval/
  authority before executing (ADR-068).

### 4. Target-side deployment lock

Local activation and rollback are serialized on the target by
`/run/nod/deploy.lock`:

- `LocalDeployer` acquires the lock before activation/rollback through
  `LocalHostLock` (or an elevated `flock` wrapper script when the process is
  not root and cannot create `/run/nod`); lock contention maps to
  `NodError::Busy`/`host.busy` (retryable, exit 4).
- Root activation uses a detached transient systemd unit (`systemd-run
  --no-block --collect --unit nod-activate-...`) with a durable activation
  record when root/systemd is available (ADR-085). The wrapper owns the
  deployment lock for the whole switch and records its exit status outside the
  calling daemon's cgroup/lifetime; non-root/non-systemd hosts use the wrapped
  command. Rollback uses the same detached record/lock flow.
- Activation updates `/nix/var/nix/profiles/system` for `switch`/`boot` and
  invokes the closure's `bin/switch-to-configuration <action>` (or the generic
  activation binary when the closure has none), capturing activation markers
  for touched units. Real NixOS `switch` success is verified against both the
  profile and `/run/current-system`; an in-flight or completed record from a
  previous daemon is reconciled/waited for without duplicate activation.
- Health verification during an active deployment acquires the lock
  non-blocking and reports `HealthVerdict::Unverified` with reason
  `deployment in progress` if busy; it never reports Healthy/Degraded from a
  partial sample and never triggers rollback from that verdict. The daemon's
  sync lock remains a separate single-reconciler PID lock.

### 5. Removed paths and out-of-band lifecycle boundaries

Removed: `SshCliDeployer`, SSH health/store adapters, SSH bridge/remote daemon
control, `SshArgs`/`ssh_args`/`NIX_SSHOPTS`, `nod ssh`, `nod repl`, remote
script activation, `TargetKind`/fixed `HostRole`, `nod bootstrap`,
`nixos-anywhere`/`disko` integration and `ProvisionerPort` bootstrap. Host
inventory carries node ids/peer endpoints/expected capabilities; `nod init`
scaffolds templates and `nod iso` builds installation media locally through an
ISO builder port. Installing/starting the node runtime, delivering one-time
enrollment tokens and rescuing an unreachable node are out of band (NixOS
module/image/installer/console/operator external tools); external SSH is
allowed for rescue by the operator but is not a nod adapter.

## Consequences

- The fleet engine keeps one planning/rollout/health/rollback semantics while
  execution is routed to node capabilities; there is no SSH dependency or
  remote shell in the core.
- A target's `NodeDescriptor` (capabilities/versions) is the routing contract;
  mismatches fail loudly instead of silently using a weaker path.
- The target-side lock prevents concurrent activation/rollback and protects
  health verdicts; deployment state and rollback semantics remain unchanged.
- `exec.command` provides an audited, disabled-by-default, argv-only operator
  escape hatch without exposing a shell to MCP or peers.
- Out-of-band bootstrap/rescue means nod cannot install itself on an
  unreachable machine; deployment assumes the runtime is already installed and
  enrolled (or local).

## Rejected alternatives

- **Keep SSH as an optional execution adapter** — re-creates the removed
  attack surface and dual execution model; node capabilities cover all
  operations.
- **Execute arbitrary shell scripts remotely** — makes policy/approval/audit
  coarse and reintroduces interactive shell semantics; argv-only
  `exec.command` is opt-in and audited.
- **Fallback to local/weaker executor when a capability is missing** — would
  silently run work on the wrong machine; typed capability/transport errors
  are required.
- **Let activation run without a target-side lock** — concurrent deploy and
  health checks can observe/act on a half-applied system; the lock is the
  final local serialization point.
- **Keep `nod bootstrap`/`nixos-anywhere` inside nod** — provisioning a blank
  machine needs an out-of-band transport; nod does not own that.

## Implementation

`infrastructure/execution.rs` (local handler), `application/execution.rs`
(`ExecutionRouter`), `infrastructure/node_protocol.rs` (`RemoteNodePort`),
`infrastructure/deployment/{local_deployer.rs,host_lock.rs,activation.rs}`,
`infrastructure/source.rs`, `node/src/local/exec_fleet.rs`,
`commands/exec.rs`, `domain/node_config.rs` (`ExecConfig`),
`domain/capability.rs` and tests/VM checks. See
[ssh-free-execution-and-routing.spec.md](../spec/ssh-free-execution-and-routing.spec.md).
