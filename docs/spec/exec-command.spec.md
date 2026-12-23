# nod — Remote Command Execution Specification

> Current behavior for `nod exec`: an argv-only `exec.command` capability
> across targets selected with `[TARGET/GLOB] [--tag] [--role] [--all]`.
> There is no remote shell or PTY transport; the capability is disabled by
> default, policy and approval gated, audited, and not exposed through MCP.
> See ADR-067 and `ssh-free-execution-and-routing.spec.md`.

## Behavior

- `exec.command` must be enabled in node configuration
  (`[exec.command] enabled = true`, optional `timeout_secs`, default 60s in
  the executor) and be advertised as an effective capability; otherwise the
  capability call fails closed (`capability.unavailable` /
  `capability.precondition`). The handler also requires the `exec.command`
  runtime feature.
- Target resolution uses the shared selector grammar (`TargetAxes`, default
  `local`), and targets must advertise `exec.command` (or have no declared
  capability expectation, in which case the executor enforces availability).
- The command is an argv vector; there is no `--sudo` CLI flag and no shell
  quoting. The executor launches the executable with its arguments directly
  (stdin null, captured stdout/stderr, `kill_on_drop`) and returns
  `{ exit_code, stdout, stderr, success, duration_ms }`. No interactive
  session is created.
- The CLI leaf is classified by the CLI policy table as `cli_exec`
  (`destructive`, evaluated host-agnostically with an empty host list) before
  dispatch. The per-target capability handler separately evaluates
  `exec.command` policy and approval (`--approval-id` is passed as an argument
  and consumed by destructive enforcement), and records an audit entry with
  operation `command`, actor/actor chain, executor descriptor, capability,
  correlation id, outcome and duration.
- Execution is routed through `CapabilityExecutorPort`/`ExecutionRouter` to
  the local or remote node capability; a remote node runs the same argv
  handler locally.
- `--concurrency` bounds in-flight hosts; `--fail-fast` marks remaining hosts
  with exit code `-1` and `aborted by --fail-fast` without starting them.
- `--json` emits an array of per-host rows
  `{ host, exit_code, stdout, stderr, duration_ms }` in a standard envelope;
  any failed host yields an aggregate deployment error with the rows in
  details.
- Transport, policy, approval or capability failures are per-host failures
  and never panic the fleet run.
