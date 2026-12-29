# ADR-052: Enforceable Daemon Ownership

> **Historical note (I8):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context.
>
> **Amended by GitOps 2.0 (ADRs 075–078):** GitOps scopes moved from `DaemonEndpointConfig` to `NodConfig.node.gitops` (module `options.nod.node.gitops`). Ownership preflight now runs only for a GitOps worker: an undeclared or mismatched self host is `ownership.scope_mismatch`, an overlap with another enabled declared GitOps scope is `ownership.overlap`, and runtime-only/builder/pull hosts have no scope and never participate. The sync lock is acquired only for a GitOps worker; the runtime instance lock is separate. Normalized scopes (`targets=["all"]` → `all=true`, sorted targets) are used for equality/overlap.

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-050 (fleet ownership and deployment locks), ADR-048 (daemon runtime and control protocol)
- **Related:** ADR-047 (machine interface contract), ADR-051 (governance policy), [daemon-ownership.spec.md](../spec/daemon-ownership.spec.md)

## Context

ADR-050 made overlapping daemon scopes visible in `daemon_fleet_status` and
exposed `daemon.enable` and `daemon.socket` as host inventory metadata. The
single-writer rule remained an operator invariant: nothing prevented a daemon
from starting with a scope that differed from its own declaration or overlapped
another enabled daemon, and two daemons could silently reconcile the same
hosts.

The scope declaration also was not carried into `NodConfig.daemon`: the module
emitted `targets`, `all`, `tag` and `role`, but the Rust endpoint struct only
deserialized `enable` and `socket`. An enforceable preflight needs the full
declared scope and a conservative overlap test that never rejects provably
disjoint scopes.

## Decision

### 1. Declared scopes and conservative overlap

GitOps scope is declared in `NodConfig.node.gitops` and normalized by
`GitOpsConfig::scope_summary()` (ADR-075). `DeclaredDaemon::from_host` projects
a discovered host's runtime endpoint metadata (`nod_config.daemon.enable`,
`socket`) plus its optional normalized `node.gitops` scope; `DaemonEndpointConfig`
itself carries only endpoint metadata.

`domain/daemon_ownership.rs` defines:

- `DeclaredDaemon { host, enable, socket, scope: Option<ScopeSummary> }`,
  projected from a discovered host's `nod_config.daemon` and `nod_config.node.gitops`
  (`None` for runtime-only/builder/pull hosts).
- `OwnershipConflict { hosts: Vec<String>, reason: String }`.
- `scope_equals(left, right)`: compares fields exactly, treating target lists
  as unordered sets.
- `scopes_overlap(left, right)`: `all` on either side overlaps anything; an
  empty target list imposes no target restriction; target lists overlap unless
  every pair is two different exact literals (a glob on either side
  conservatively overlaps); tag and role conflicts rule out overlap only when
  both sides specify different values.
- `ownership_conflicts(declared, self_host, actual_scope)`: conflicts between
  the running scope and other enabled declarations, excluding the self host;
  conflicts are sorted.
- `declared_conflicts(declared)`: pairwise conflicts among enabled
  declarations, sorted deterministically.

### 2. Startup preflight

A GitOps worker runs an ownership preflight during startup, after the runtime
lock (and, for a GitOps worker, the sync lock) are acquired and the control
socket is bound and served with lifecycle `starting`, and before the local
self-check, provider loading, transports and transition to `running`. The
preflight is skipped entirely for runtime-only, pull-only and integration-only
daemons (ADR-075). It discovers hosts with `discover_hosts_strict` (fail closed
on discovery failure with a configuration error naming the ownership preflight)
and determines the self host from the discovered `is_self` host, falling back
to the OS hostname.

Two refusals are possible:

- If the self host has no declared `node.gitops` scope (undeclared) or its
  declared normalized scope is not equal to the runtime's actual scope, startup
  fails with a refused error code `ownership.scope_mismatch` and no
  conflicting-host details.
- If the runtime scope conservatively overlaps another enabled declared GitOps
  scope, startup fails with a refused error code `ownership.overlap`; details
  carry the sorted conflicting host names. Runtime-only hosts have no scope and
  never conflict.

On refusal the runtime emits `daemon_stopped`, does not emit `daemon_started`,
flushes the journal, removes the control socket and releases the runtime/GitOps
locks. Both ownership refusals have kind `refused` and exit code 3.

### 3. `daemon_ownership` operation

The catalog gains `daemon_ownership` (read-only, scope `none`, pure,
`open_world: true`, `mcp_exposed: true`, not streaming). Its input is `{}` and
its output is:

```text
{ daemons: Vec<DeclaredDaemonInfo { host, enable, socket, scope, is_self }>,
  conflicts: Vec<OwnershipConflict { hosts, reason }> }
```

`daemons` lists every discovered host endpoint in sorted host order
(including disabled declarations and runtime-only hosts with no scope), marks
the local machine with `is_self`, and `conflicts` is the pairwise report over
enabled GitOps scope declarations. The CLI exposes
`nod daemon ownership [--flake PATH]` with human and `--json` output. The
operation is read-only and available in MCP read-only mode.

### 4. Live warnings remain

`daemon_fleet_status` keeps its live warnings: when two answering daemons
report the same repository/branch with overlapping scopes, the warning names
both hosts. Preflight prevents a new conflicting GitOps worker from starting;
the live warning still describes daemons that were already running or whose
configuration changed underneath them. Runtime-only nodes have no repo/scope
and produce no overlap warnings.

## Consequences

- A GitOps worker refuses to start when its runtime scope contradicts or is
  undeclared by its own `node.gitops` scope, or may overlap another declared
  enabled GitOps daemon, before it performs work; runtime-only/pull/provider
  daemons skip preflight.
- The overlap test is conservative: it never rules out a possible conflict
  based on a glob, while exact disjoint targets and explicit tag/role
  differences are accepted; normalized scope equality treats targets as sets
  and `targets=["all"]` as `all=true`.
- The declared scope round-trips from `options.nod.node.gitops` through
  `config.nod.node.gitops` into `NodConfig` and `daemon_ownership`; runtime
  endpoint metadata (`enable`, `socket`) stays in `config.nod.daemon`.
- Operators can inspect the declared topology and conflicts without a running
  daemon.
- Discovery failure during preflight fails closed; a GitOps worker never starts
  with an unknown ownership picture.

## Rejected alternatives

- **A global ownership registry or lock service** — adds a trust boundary and
  violates the agentless model; startup preflight over the fleet declaration is
  local and deterministic.
- **Refusing only when scopes are identical** — misses partial overlap; the
  conservative overlap rules are cheap and safer.
- **Treating a glob as disjoint unless equal** — wrong: two different globs can
  select the same host; only two different exact literals are provably disjoint.
- **Warning instead of refusing at startup** — warnings do not prevent two
  writers; refusal happens before any deployment or provider work.
- **Treating runtime-only hosts as GitOps writers** — produced false overlap
  refusals and blocked runtime-only/pull/provider nodes; only declared
  `node.gitops` scopes participate.
- **Allowing an undeclared self GitOps worker** — manual CLI scope without a
  declared matching scope could silently overlap a declared controller; fail
  closed with `ownership.scope_mismatch`.

## Implementation

Delivered by the daemon ownership phase and GitOps 2.0 G1:
`domain/daemon_ownership.rs`, `application/operations/daemon.rs`, the startup
preflight in `nod-node/src/daemon/{ownership,runtime}.rs`, the
`daemon_ownership` catalog operation and CLI subcommand, module metadata and
assertions, and schema snapshots. See
[daemon-ownership.spec.md](../spec/daemon-ownership.spec.md).
