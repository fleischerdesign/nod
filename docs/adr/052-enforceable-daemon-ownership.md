# ADR-052: Enforceable Daemon Ownership

> **Historical note (I8):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context.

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

`DaemonEndpointConfig` in `domain/config.rs` gains `targets: Vec<String>`,
`all: bool`, `tag: Option<String>` and `role: Option<String>` (serde camelCase
with defaults). `DaemonEndpointConfig::scope()` projects them onto the shared
`ScopeSummary { targets, all, tag, role }`.

`domain/daemon_ownership.rs` defines:

- `DeclaredDaemon { host, enable, socket, scope }`, projected from a discovered
  host's `nod_config.daemon`.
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

The daemon runs an ownership preflight during startup, after the sync lock is
acquired and the control socket is bound and served with lifecycle `starting`,
and before the local self-check, provider loading and transition to `running`.
The preflight discovers hosts with `discover_hosts_strict` (fail closed on
discovery failure with a configuration error naming the ownership preflight)
and determines the self host from the discovered `is_self` host, falling back
to the OS hostname.

Two refusals are possible:

- If the self host declares its daemon enabled and its declared scope is not
  equal to the runtime's actual scope, startup fails with a refused error code
  `ownership.scope_mismatch` and no conflicting-host details.
- If the runtime scope conservatively overlaps another enabled declared daemon,
  startup fails with a refused error code `ownership.overlap`; details carry
  the sorted conflicting host names. This check runs even when the self host
  is not declared as a daemon.

On refusal the runtime emits `daemon_stopped`, does not emit `daemon_started`,
flushes the journal, removes the control socket and releases the sync lock.
Both ownership refusals have kind `refused` and exit code 3.

### 3. `daemon_ownership` operation

The catalog gains `daemon_ownership` (read-only, scope `none`, pure,
`open_world: true`, `mcp_exposed: true`, not streaming). Its input is `{}` and
its output is:

```text
{ daemons: Vec<DeclaredDaemonInfo { host, enable, socket, scope, is_self }>,
  conflicts: Vec<OwnershipConflict { hosts, reason }> }
```

`daemons` lists every discovered host in sorted host order (including disabled
declarations), marks the local machine with `is_self`, and `conflicts` is the
pairwise report over enabled declarations. The CLI exposes
`nod daemon ownership [--flake PATH]` with human and `--json` output. The
operation is read-only and available in MCP read-only mode.

### 4. Live warnings remain

`daemon_fleet_status` keeps its live warnings: when two answering daemons
report the same repository and branch with overlapping scopes, the warning
names both hosts. Preflight prevents a new conflicting daemon from starting;
the live warning still describes daemons that were already running or whose
configuration changed underneath them.

## Consequences

- A daemon refuses to start when its runtime scope contradicts its declaration
  or may overlap another declared enabled daemon, before it performs work.
- The overlap test is conservative: it never rules out a possible conflict
  based on a glob, while exact disjoint targets and explicit tag/role
  differences are accepted.
- The full declared scope round-trips from `options.nod.daemon` through
  `config.nod.daemon` into `NodConfig` and `daemon_ownership`.
- Operators can inspect the declared topology and conflicts without a running
  daemon.
- Discovery failure during preflight fails closed; a daemon never starts with
  an unknown ownership picture.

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
- **Skipping the overlap check when the self host is not declared** — an
  undeclared runtime scope can still overlap a declared daemon elsewhere.

## Implementation

Delivered by the daemon ownership phase: scope fields on
`DaemonEndpointConfig`, `domain/daemon_ownership.rs`,
`application/daemon/ownership.rs`, the startup preflight in
`application/daemon/runtime.rs`, the `daemon_ownership` catalog operation and
CLI subcommand, updated module metadata, and schema snapshots. See
[daemon-ownership.spec.md](../spec/daemon-ownership.spec.md).
