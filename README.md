# nod — Universal Nix Orchestration & Deployment Engine

[![Quality Gate](https://img.shields.io/badge/Quality%20Gate-100%25%20Passing-brightgreen.svg)]()
[![Architecture](https://img.shields.io/badge/Architecture-Hexagonal%20%2F%20Clean-blue.svg)]()
[![Rust](https://img.shields.io/badge/Rust-2021%20Edition-orange.svg)]()

`nod` is a production-grade, universal NixOS orchestration and deployment engine built with Rust, Tokio, Ratatui, and Clap. It discovers NixOS flake configurations, evaluates closures, stages artifacts, coordinates rolling fleet deployments, manages profile generations and garbage collection, evaluates expressions, and verifies system health with automatic rollback capabilities.

---

## 🚀 Key Features

* **Universal Target Selector**: Filter and target hosts seamlessly using `[TARGET/GLOB]`, `--tag <TAG>`, `--role <ROLE>`, or `--all`.
* **Deployment Lifecycle**: Safe progressive deployments (`switch`, `test`, `boot`, `build`, `plan`, `rollback`) with canary/batch wave strategies, canary hold/health promotion gates, maintenance windows, and auto-rollback boundaries.
* **Governance & Approvals**: TOML policy rules over actors, capabilities, host scopes, maintenance windows and blast radius; deterministic plan-hash binding; single-use approvals; authenticated actor and run ids in audit v3.
* **Store & Profile Management**: Inspect generation history (`nod generations`), pre-stage closures (`nod copy`), and perform orchestrated garbage collection (`nod gc`).
* **Flake & Lockfile Operations**: Tree-view flake inputs (`nod inputs`), inspect repository metadata (`nod metadata`), and perform locked updates with git revision diffs (`nod update`).
* **Developer & Inspection Tools**: Evaluate expressions in host configuration context (`nod eval`), spawn pre-loaded interactive sessions (`nod repl`), and view full telemetry cards (`nod info`).
* **Fleet Orchestration & Operations**: Rolling host reboots (`nod reboot`), parallel multi-host command execution (`nod exec`), and interactive SSH sessions (`nod ssh`).
* **Interactive TUI Dashboard**: Live matrix view, host details, operation logs, and a local daemon runtime/metrics/event panel powered by Ratatui (`nod dashboard`).
* **Agent-Agnostic Machine Interface**: Discover every machine-facing operation with `nod capabilities`, consume one JSON envelope and deterministic exit codes 0–4, stream operation/deployment events with `--json-stream`, and rely on committed JSON Schemas under `docs/reference/schemas/`.
* **MCP Server (`nod mcp`)**: Catalog-driven stdio MCP adapter with 23 tools (14 read-only with `--read-only`), resources `nod://guide` and `nod://capabilities`, progress notifications for supplied progress tokens, and no shell or exec tools.
* **Daemon Observation & Control**: Runtime snapshot, runtime metrics, declared ownership report, cursor-addressed event journal, asynchronous event notify hook, and trigger/pause/resume/reload/drain over a local Unix-socket JSON-RPC 2.0 protocol with an SSH bridge for remote hosts.
* **Enforceable Daemon Ownership**: Startup preflight refuses scope mismatches and conservative scope overlaps before the daemon runs; `nod daemon ownership` reports declarations and conflicts.
* **Target-Side Deployment Lock**: `/run/nod/deploy.lock` serializes activation, rollback and health verification across manual, agent and daemon deployments; contention fails fast with `host.busy` (exit 4).
* **Providers**: JSON Schema validation of provider settings, a generic manifest-driven HTTP provider (`nod-provider-http`), and conformance checks with `nod provider test`.
* **Performance & Real VM Checks**: Optional per-host/cycle timing fields, bounded parallel fleet queries (default concurrency 4), and real NixOS VM checks (`module-eval`, `vm-daemon`, `vm-fleet`).

---

## 📖 CLI Command Reference

### Deployment & Lifecycle
```bash
# Deploy and activate on a single machine or across a fleet
nod switch [TARGET/GLOB] [--tag <TAG>] [--role <ROLE>] [--all] [--strategy batch|canary]
           [--canary-hold-secs <SECS>] [--require-canary-healthy]
           [--plan-hash <HASH>] [--approval-id <ID>]

# Temporarily test a configuration without modifying the bootloader
nod test [TARGET/GLOB] [--all] [--canary-hold-secs <SECS>] [--require-canary-healthy]

# Set a configuration as default for next boot without live switching
nod boot [TARGET/GLOB] [--all] [--canary-hold-secs <SECS>] [--require-canary-healthy]

# Build system toplevel closure (optionally using a dedicated builder node)
nod build [TARGET] [--builder <BUILDER_HOST>] [--out-link <PATH>]

# Dry-run deployment plan with closure and package diff preview (returns plan_hash)
nod plan [TARGET/GLOB] [--all]

# Revert a host to its previous known-good generation
nod rollback [TARGET] [--approval-id <ID>]
```

Activation, rollback and health verification on a target are serialized by the target-side deployment lock `/run/nod/deploy.lock` across manual `nod switch`, agent `deploy_apply` and daemon sweeps. Contention fails fast with `host.busy` (retryable, exit 4), and health verification during a deployment reports `Unverified` rather than a false verdict (ADR-050).

Canary rollouts hold the first wave for `--canary-hold-secs`, re-observe its health, and promote the remaining waves only when the gate passes (ADR-054). `--require-canary-healthy` requires a `Healthy` verdict. A failed gate aborts promotion, sets `aborted`/`abort_reason` and leaves the canary deployed for inspection (no automatic rollback). Policy canary constraints combine as a minimum hold and an additive health requirement.

### Governance, Policy & Approvals
```bash
# Global policy file (overrides .nod.toml [defaults].policy; env NOD_POLICY)
nod --policy policy.toml plan web-01 --json

# Create a single-use approval bound to a capability and plan hash (CLI-only)
nod --policy policy.toml approve --capability deploy_apply --plan-hash sha256:... --ttl 15m

# List recorded approvals
nod approvals [--state-dir /var/lib/nod] [--json]

# Apply with the reviewed plan and approval
nod --policy policy.toml switch web-01 --plan-hash sha256:... --approval-id <ID> --json
```

A policy is a TOML document (`version = 1`, `default`, `approvers`, ordered
`[[rules]]`) matching actor patterns (`*`, `user:<name>`, `uid:<n>`,
`group:<name>`), capability globs, optional host scope (`hosts`, `tags`,
`roles`), effects (`allow`, `deny`, `require_approval`), `require_plan`,
`max_hosts`, `windows` (`days`, `start`, `end`, `timezone`),
`canary_hold_secs` and `require_canary_healthy`. First matching rule wins; no
policy loaded allows everything. Destructive operations accept `plan_hash`
and/or `approval_id`; approvals are single-use, expire, are bound to the
capability and plan, and reject self-approval. Refusals use exit code 3 and
stable codes `policy.*`/`plan.*`; a closed window is retryable with
`details.next_open`. Approvals are stored in `<state-dir>/approvals.json`
(`NOD_STATE_DIR` or `/var/lib/nod`). See [ADR-051](docs/adr/051-governance-policy-approvals-and-actor-audit.md).

### Flake & Lockfile Management
```bash
# List flake input hierarchies, URLs, and follow relationships
nod inputs [--flake <PATH>] [--json]

# Inspect flake repository status, git revision, and lockfile version
nod metadata [--flake <PATH>] [--json]

# Update specific flake inputs or all inputs with before/after commit deltas
nod update [INPUTS...] [--flake <PATH>] [--json]

# Run strict repository quality gates (nixfmt + deadnix + statix)
nod check [--flake <PATH>]
```

### Generations & Garbage Collection
```bash
# Inspect installed system profile generations across hosts
nod generations [TARGET/GLOB] [--all] [--json]

# Collect garbage and delete obsolete generations with retention rules
nod gc [TARGET/GLOB] [--all] [--keep 5] [--older-than 14d] [--dry-run] [--json]

# Pre-stage system closures on remote nodes without activating
nod copy [TARGET/GLOB] [--all] [--to <URI>] [--from <URI>]

# Deduplicate identical files in Nix stores via hardlinks across hosts
nod store optimize [TARGET/GLOB] [--all] [--json]

# Push built system closures to remote binary caches (S3, SSH, HTTP)
nod cache push [TARGET/GLOB] [--all] [--cache <URI>] [--concurrency 4] [--json]
```

### Secrets & Security
```bash
# Pre-flight secret decryptability and recipient verification (sops / agenix / custom)
nod secrets check [TARGET/GLOB] [--all] [--json]

# Fleet-wide secret re-encryption and recipient rotation
nod secrets rekey [TARGET/GLOB] [--all] [--dry-run] [--no-backup] [--json]
```

### Developer, Diagnostics & Fleet Tools
```bash
# Evaluate arbitrary Nix expressions in host context
nod eval 'config.services.nginx.enable' [TARGET] [--all] [--raw] [--json]

# Open interactive nix repl pre-seeded with { flake, host, config, options, pkgs }
nod repl [TARGET]

# View comprehensive diagnostic card (kernel, uptime, generations, systemd health)
nod info [TARGET/GLOB] [--all] [--json]

# Rolling coordinated reboot with automatic recovery verification
nod reboot [TARGET/GLOB] [--all] [--strategy batch] [--batch-size 1] [--timeout 180]

# Parallel remote command execution across the fleet
nod exec [TARGET/GLOB] [--all] [--sudo] -- uname -a

# Open interactive SSH shell or run remote command
nod ssh [TARGET] [--sudo]

# Launch interactive Ratatui TUI dashboard
nod dashboard

# View persistent deployment and rollback audit history
nod audit [TARGET] [--limit 20] [--json]
```

### Topology Graphs & Inventory Export
```bash
# Render fleet topology diagram in Mermaid, Graphviz DOT, or JSON
nod graph [--format mermaid|dot|json]

# Export fleet inventory to Ansible YAML or Prometheus Service Discovery JSON
nod export ansible
nod export prometheus
nod export json
```

### Day-0 Provisioning & Scaffolding
```bash
# Scaffold a fresh Nix flake repository with nod configuration templates
nod init [DIR] [--template minimal|fleet|server]

# Bootstrap a bare-metal machine from live ISO using nixos-anywhere and disko
nod bootstrap <TARGET> --ip <IP> [--no-disko] [--no-kexec]

# Build a bootable installer ISO or disk image for a host
nod iso [TARGET] [--format iso|raw-efi|qcow2]
```

### GitOps & Watch Mode
```bash
# Live auto-preview: rebuild and preview plan diffs on file changes
nod watch [TARGET/GLOB] [--tag] [--role] [--all] [--interval 2]

# Automated pull-based GitOps synchronization
nod sync [--remote origin] [--branch main] [--once] [--interval 60]
         [--canary-hold-secs <SECS>] [--require-canary-healthy]
         [--plan-hash <HASH>] [--approval-id <ID>]

# Reconciler view: deployed vs verified, per-host health; --offline skips the remote head check
nod sync status [TARGET/GLOB] [--all] [--tag TAG] [--role ROLE] [--drift] [--offline]

# Background systemd GitOps daemon (run mode)
nod daemon [SYNC FLAGS] [--socket PATH] [--policy PATH] [--event-notify COMMAND]
```

### Providers & Reconciliation
```bash
# Inspect and test provider executables against the protocol
nod provider list --dir ./providers
nod provider inspect /path/to/nod-provider
nod provider schema /path/to/nod-provider
nod provider test /path/to/nod-provider
nod provider test /path/to/nod-provider --settings settings.json --write

# Read-only summary of every declared provider (calls each API)
nod provider status
nod provider status --json

# Observe and plan a declared provider; add --apply to write
nod reconcile cloudflare
nod reconcile cloudflare --apply [--plan-hash <HASH>] [--approval-id <ID>]

# Take ownership of resources that already match the declaration
nod provider adopt cloudflare
nod provider adopt cloudflare --apply

# The reconciler's own view: deployed vs verified, per-host health
nod sync status
```

`unowned` is the onboarding signal: declared resources that exist and match
but do not carry the provider's marker. `0` means drift correction is active.
A provider may also expose a singleton such as `zone.settings`, which is only
ever updated (ADR-033). `nod status` is the live reachability matrix;
`nod sync status` is the reconciler's stored view. `nod config --json` prints
the effective operational configuration with its provenance; `--format` on
`graph` and `iso` selects an artifact, not a report serialization.

Provider settings are validated by the core against the handshake
`settings_schema` (JSON Schema 2020-12) before observe/plan/apply; missing or
empty schemas allow any settings, and failures report a path such as
`settings/baseUrl`. The generic HTTP provider lives in `providers/http/` and
ships as the `nod-provider-http` flake package: it is manifest-driven
(`provider.json`, protocol 1, capabilities `[]`, ownership `marker`) and
configured by `baseUrl`, `resources`, optional `tokenEnv` and `headers`. See
[docs/provider-authoring.md](docs/provider-authoring.md) and
[ADR-055](docs/adr/055-provider-settings-validation-and-http-provider.md).

### Agent & Machine Interface
```bash
# List the 24-operation capability catalog (human table or JSON envelope)
nod capabilities
nod capabilities --json

# Global output and governance flags replace per-command --json flags
nod --json <command> ...
nod --json-stream <command> ...          # 9 streaming operations; CLI-only daemon events --follow
nod --log-format text|json <command> ...
nod --color auto|always|never <command> ...
nod --policy <PATH> <command> ...        # overrides [defaults].policy; env NOD_POLICY
```

Every `--json` command prints one envelope (`schema_version`, `ok`, `operation`, `data` or `error`) on stdout; logs always go to stderr. Exit codes are 0 (success), 1 (operation failure), 2 (invalid input or configuration), 3 (refused before acting) and 4 (unavailable, busy or incompatible). Policy/plan refusals use exit 3 with `policy.*`/`plan.*` codes; `policy.window_closed` is retryable with `details.next_open`. Input/output schemas are committed under `docs/reference/schemas/`; see [docs/agent-guide.md](docs/agent-guide.md) for the full operating contract and `nod capabilities --json` for operation metadata.

The catalog has 24 operations: `capabilities_list`, `fleet_status`, `fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`, `rollback_apply`, `sync_status`, `sync_plan`, `sync_apply`, `daemon_status`, `daemon_metrics`, `daemon_fleet_status`, `daemon_ownership`, `daemon_events`, `daemon_trigger`, `daemon_pause`, `daemon_resume`, `daemon_reload`, `daemon_drain`, `provider_status`, `provider_plan`, `provider_apply` and `audit_list`. Nine operations declare `streaming_events: true`: `fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`, `rollback_apply`, `sync_plan`, `sync_apply`, `provider_plan` and `provider_apply`.

### MCP Server
```bash
# Run the stdio MCP server for one flake (add --read-only for observation-only)
nod mcp [--flake PATH] [--read-only]
```

`nod mcp` runs a stateless per-agent stdio MCP process: stdout is protocol only and logs go to stderr. It exposes 23 catalog tools (all except `capabilities_list`), 14 of which remain with `--read-only`; read-only mode also rejects calls to mutating tools with a `mcp.read_only` error envelope. Two resources are exposed: `nod://guide` (the embedded `docs/agent-guide.md`) and `nod://capabilities` (the catalog JSON). There are no shell, exec, ssh, repl or dashboard tools, no HTTP/SSE transport and no MCP Tasks. Long-running tools execute synchronously and return the final envelope; if the client supplies a progress token, the server forwards emitted operation/deployment/cycle events as `notifications/progress` with strictly increasing progress values, without changing the final result. Asynchronous control is `daemon_trigger` followed by `daemon_events` (MCP never follows events).

Generic MCP client configuration:

```json
{
  "mcpServers": {
    "nod": {
      "command": "nod",
      "args": ["mcp", "--flake", "."]
    }
  }
}
```

Use an absolute `--flake` path when the client's working directory is not the repository, and add `--read-only` for observation-only agents.

### Daemon Observation & Control
```bash
# Run the daemon (default socket /run/nod/daemon.sock)
nod daemon [SYNC FLAGS] [--socket PATH] [--policy PATH] [--event-notify COMMAND]

# Read the runtime snapshot locally or across enabled inventory daemons
nod daemon status [--host HOST | --all] [--socket PATH] [--flake PATH]

# Read runtime counters/gauges (Prometheus text by default, or JSON envelope)
nod daemon metrics [--host HOST] [--socket PATH] [--format prometheus|json]

# Report declared daemon ownership scopes and conservative conflicts
nod daemon ownership [--flake PATH] [--json]

# Read a cursor-addressed event page, or follow live events (CLI-only stream)
nod daemon events [--host HOST] [--socket PATH] [--after CURSOR] [--tail N] [--limit N] [--flake PATH]
nod daemon events [--host HOST] [--socket PATH] --follow --json-stream [--flake PATH]

# Control a daemon
nod daemon trigger|pause|resume|reload|drain [--host HOST] [--socket PATH] [--flake PATH]
```

Daemon control speaks newline-delimited JSON-RPC 2.0 over a local Unix domain socket (`/run/nod/daemon.sock`, mode 0660) with Linux peer-credential authorization for mutating methods; `--host HOST` tunnels the same protocol through the hidden `nod daemon bridge` over SSH. SSH is the only remote transport; there is no TCP listener. `--socket` is optional on control subcommands: a named host falls back to its configured `nod_config.daemon.socket`, while local targets default to `/run/nod/daemon.sock`. `nod daemon status --all` queries only inventory hosts with `daemon.enable == true` on their configured sockets and reports per-host errors in the data (exit 0 if the query ran). `nod daemon events --follow --json-stream` is the CLI-only streaming mode: `--json` and `--tail`/`--limit` cannot be combined with `--follow`; a `shutdown` close exits 0 without a final result line, while a `lagged` close emits a `daemon.subscription_lagged` result error line and exits 4.

Startup runs an ownership preflight after the socket is bound and served with lifecycle `starting` and before self-check/provider loading. A self-declared scope mismatch fails with `ownership.scope_mismatch`; a conservative overlap with another enabled declared daemon fails with `ownership.overlap` and details listing conflicting hosts. Discovery failure fails closed. A refusal emits `daemon_stopped` (not `daemon_started`) and removes the socket. `nod daemon ownership` reports every declaration (host, enable, socket, scope, is_self) and pairwise conflicts without a running daemon.

Runtime metrics are part of the snapshot and `nod daemon metrics`: cycle, host, provider, gate and event counters plus `last_cycle_duration_ms` and `uptime_secs`. Prometheus output uses `nod_*_total` counters and gauges `nod_last_cycle_duration_ms` and `nod_uptime_seconds`; `--format json` or global `--json` returns the `daemon_metrics` envelope. `--event-notify COMMAND` (module option `eventNotify`) forwards each `EventRecord` JSON line asynchronously to `sh -c COMMAND` through a bounded 256-record queue; failures are logged and never stop the daemon. The dashboard (`nod dashboard`) adds a `Daemon` tab (Matrix → Details → Logs → Daemon) showing lifecycle, schedule, metrics, providers, last cycle and recent events, with a `Daemon not running` state when the local socket is unavailable.

The NixOS module (`modules/nixos/default.nix`, exported via `flake.nix`) provides `options.nod.daemon`, including `enable`, `socket`, `package`, `flakePath`, `configFile`, `policyFile` (rendered as `--policy`), `eventNotify` (`--event-notify`), `stateDir`, sync/selection flags, `canaryHoldSecs` (`--canary-hold-secs`) and `requireCanaryHealthy` (`--require-canary-healthy`), `targets`, `all`, `tag`, `role` and the service user/group/timeout/PATH settings. When enabled, the module renders `systemd.services.nod-daemon` with `RuntimeDirectory = "nod"` (mode `0750`), `StateDirectory` derived from `stateDir` under `/var/lib`, and a PATH with bash, coreutils, gawk, git, nix and openssh. The declared daemon scope (`enable`, `socket`, `targets`, `all`, `tag`, `role`) is emitted in `config.nod.daemon` for ownership preflight and inventory queries. See [ADR-048](docs/adr/048-daemon-runtime-and-control-protocol.md), [ADR-050](docs/adr/050-fleet-ownership-and-deployment-locks.md), [ADR-052](docs/adr/052-enforceable-daemon-ownership.md) and [ADR-053](docs/adr/053-observability-streaming-metrics-and-event-notify.md).

### Flake Packages & Checks
```bash
# Build the core binary and provider packages
nix build .#default
nix build .#nod-provider-http
nix build .#nod-provider-cloudflare
nix build .#nod-provider-authentik
nix build .#nod-provider-example

# Run the full check suite (providers, module-eval, vm-daemon, vm-fleet)
nix flake check

# Run individual checks on a KVM-capable Linux host
nix build .#checks.x86_64-linux.module-eval
nix build .#checks.x86_64-linux.vm-daemon
nix build .#checks.x86_64-linux.vm-fleet
```

`module-eval` verifies the rendered daemon unit and every module option's flag
(including `policyFile`, `eventNotify`, `canaryHoldSecs` and
`requireCanaryHealthy`). `vm-daemon` boots a real NixOS VM with systemd and the
module, exercising socket permissions/peer credentials, status, journal,
follow, trigger/pause/resume/reload/SIGHUP/drain and reader authorization.
`vm-fleet` boots control and target VMs and exercises the real SSH bridge,
`nix build`/`nix copy`, SSH deployer, rollback, target deployment lock
(`host.busy` exit 4), `Unverified` health during a held lock and lock release,
using a fake closure whose `switch-to-configuration` records an activation
marker instead of rebuilding NixOS. Deliberate VM limits: canary gates and
full sync cycles are not covered there, journal rotation at 8 MiB is not
exercised, and cursor expiry is tested with an unknown cursor; those paths are
covered by in-process tests. See [ADR-057](docs/adr/057-real-nixos-vm-verification.md).

---

## 🤖 Agent & Control Plane

The CLI, MCP server, daemon control server and SSH bridge are thin adapters over one typed operation catalog. The machine contract is schema version 1:

* **ADRs**: [047 — Machine Interface Contract](docs/adr/047-machine-interface-contract.md), [048 — Daemon Runtime and Control Protocol](docs/adr/048-daemon-runtime-and-control-protocol.md), [049 — MCP Adapter](docs/adr/049-mcp-adapter.md), [050 — Fleet Ownership and Deployment Locks](docs/adr/050-fleet-ownership-and-deployment-locks.md), [051 — Governance Policy, Approvals and Actor Audit](docs/adr/051-governance-policy-approvals-and-actor-audit.md), [052 — Enforceable Daemon Ownership](docs/adr/052-enforceable-daemon-ownership.md), [053 — Observability, Streaming, Metrics and Event Notify](docs/adr/053-observability-streaming-metrics-and-event-notify.md), [054 — Rollout Gates, Maintenance Windows and Canary](docs/adr/054-rollout-gates-maintenance-windows-and-canary.md), [055 — Provider Settings Validation and HTTP Provider](docs/adr/055-provider-settings-validation-and-http-provider.md), [056 — Performance Instrumentation and Bounded Parallel Queries](docs/adr/056-performance-instrumentation-and-bounded-parallel-queries.md), [057 — Real NixOS VM Verification](docs/adr/057-real-nixos-vm-verification.md)
* **Specifications**: [machine-interface.spec.md](docs/spec/machine-interface.spec.md), [daemon-control.spec.md](docs/spec/daemon-control.spec.md), [mcp-server.spec.md](docs/spec/mcp-server.spec.md), [governance-policy.spec.md](docs/spec/governance-policy.spec.md), [daemon-ownership.spec.md](docs/spec/daemon-ownership.spec.md), [observability-metrics.spec.md](docs/spec/observability-metrics.spec.md), [rollout-gates-canary.spec.md](docs/spec/rollout-gates-canary.spec.md), [provider-settings-http.spec.md](docs/spec/provider-settings-http.spec.md), [performance-concurrency.spec.md](docs/spec/performance-concurrency.spec.md), [nixos-vm-verification.spec.md](docs/spec/nixos-vm-verification.spec.md)
* **Agent guide**: [docs/agent-guide.md](docs/agent-guide.md) — embedded in `nod mcp` as `nod://guide`
* **Provider authoring**: [docs/provider-authoring.md](docs/provider-authoring.md)

---

## 🏛 Architecture

`nod` strictly adheres to **Hexagonal Architecture (Clean / 4 Layers)**:

1. **Domain Layer (`src/domain/`)**: Pure business logic, value objects, entities (`HostEntity`, `HostRole`, `SshProfile`, `SystemGeneration`, `EvalResult`, `HostInfo`), and SPI Port traits (`EvaluatorPort`, `DeployerPort`, `StorePort`, `FlakePort`, `AuditStorePort`, `HealthCheckerPort`). Zero I/O or external tool dependencies.
2. **Application Layer (`src/application/`)**: Use cases orchestrating operations (`SwitchUseCase`, `ListGenerationsUseCase`, `CollectGarbageUseCase`, `EvalFleetUseCase`, `InspectInfoUseCase`, `RebootFleetUseCase`), target selection, and `AppContext` (DI container).
3. **Infrastructure Layer (`src/infrastructure/`)**: Concrete adapters implementing SPI ports (`NixCliEvaluator`, `SshCliDeployer`, `LocalDeployer`, `NixCliFlakeStore`, `JsonAuditStore`, `SystemdChecker`, `TomlConfigStore`).
4. **Presentation Layer (`src/commands/` & `src/ui/`)**: Presentation glue wiring Clap CLI commands and Ratatui TUI to application use cases via `wiring::production(...)`.

---

## 🧪 Quality Gate & Testing

All contributions must pass the strict Quality Gate with 0 warnings:

```bash
# Run entire test suite (100% pass required)
cargo test

# Run strict linter (zero-warning policy)
cargo clippy --all-targets -- -D warnings

# Verify formatting
cargo fmt --check

# Build release binary or Nix package
cargo build --release
# or
nix build

# Flake gate (providers, module-eval, vm-daemon, vm-fleet; VM checks need KVM)
nix flake check
```

The flake checks are `providers`, `module-eval`, `vm-daemon` and `vm-fleet`. The VM checks use `pkgs.testers.nixosTest` and are run on a KVM-capable Linux host.

---

## 📜 Documentation

* **Architecture Decision Records**: [`docs/adr/`](docs/adr/)
* **Specifications**: [`docs/spec/`](docs/spec/)
* **Architecture Roadmap**: [`docs/architecture/roadmap.md`](docs/architecture/roadmap.md)
* **Architecture Overview**: [`docs/architecture/overview.md`](docs/architecture/overview.md)

---

## License

Dual-licensed under either of

* [MIT](LICENSE-MIT)
* [Apache License, Version 2.0](LICENSE-APACHE)

at your option. Unless you explicitly state otherwise, any contribution you
intentionally submit for inclusion in this project shall be dual-licensed as
above, without any additional terms or conditions.
