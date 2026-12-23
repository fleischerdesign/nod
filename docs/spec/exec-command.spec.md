# nod — Remote Command Execution Specification

> Current behavior for `nod exec`: an argv-only `exec.command` capability across
> targets selected with `[TARGET/GLOB] [--tag] [--role] [--all]`. There is no
> remote shell or PTY transport; the capability is disabled by default, policy
> and approval gated, audited, and not exposed through MCP.

## Behavior

- Target resolution uses the shared selector grammar (`TargetAxes`, default
  `local`), and targets must advertise `exec.command` (or have no declared
  capability expectation, in which case the executor enforces availability).
- The command is an argv vector; `--sudo` prepends `sudo`. No shell quoting or
  interactive session is created.
- Execution is routed through `CapabilityExecutorPort`/`ExecutionRouter` to the
  local or remote node capability; the node runtime runs the argv locally and
  returns `{ exit_code, stdout, stderr, duration_ms, success }`.
- `--concurrency` bounds in-flight hosts; `--fail-fast` marks remaining hosts
  with exit code `-1` and `aborted by --fail-fast` without starting them.
- `--json` emits an array of per-host rows
  `{ host, exit_code, stdout, stderr, duration_ms }` in a standard envelope;
  any failed host yields an aggregate deployment error with the rows in details.
- Transport, policy, approval or capability failures are per-host failures and
  never panic the fleet run.
