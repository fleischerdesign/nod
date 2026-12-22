# nod — Architecture Roadmap

> **Status:** Current — tracks `nod` v2/v3 capabilities against the ADRs under [`../adr`](../adr) and the specs under [`../spec`](../spec). Entries marked **✅ shipped** are fully implemented, tested, and shipped; the rest are planned capabilities.

## Overview & Purpose

`nod` is the **Universal Nix Orchestration & Deployment Engine v3**: it discovers
`nixosConfigurations`, evaluates them to store closures, transfers and switches
system configurations on local or remote machines (with or without bootloader
registration), manages Nix profiles & flake lockfiles, verifies health, and reports diagnostics.

Every host-operating entry inherits the **Unified Target Selector** (ADR-006):
`[TARGET/GLOB]`, `--tag`, `--role`, and `--all` behave identically to `switch`,
narrowing by **boolean AND (set-intersection)** and staying order-free.

The engine is built on robust architectural foundations:

- **Single composition root** — `wiring::production(...)` in
  `src/commands/wiring.rs`, called by `main.rs`, constructs the DI container with evaluator, deployers, config store, audit store, and generation store (ADR-008, ADR-014, ADR-015).
- **Effective connection profile** — the resolved `SshProfile` flows through the
  deploy port from the caller (ADR-007).
- **Centralized target resolution** — `resolve_targets` + `DefaultScope` in
  `application/selection.rs` is the single ADR-006 selection idiom used by every
  command (ADR-008).
- **Quality Gates** — strict CI quality gates (`cargo test` 100%, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `nix flake check` including module-eval and VM checks, `deadnix`, `statix`, `nixfmt`).

---

## Theme 1 — Lifecycle & Deployment

The core activate/switch lifecycle: compile, transfer, and activate per-generation.

| Command | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod switch [TARGET/GLOB] [--tag] [--role] [--all]` | Build, copy, and **activate** — write the new generation to the store and register it as the boot default via `switch-to-configuration`. | ✅ shipped | Application use case + transfer/switch ports + ADR-006 selector + ADR-003 state machine. |
| `nod test [TARGET/GLOB] [--tag] [--role] [--all]` | **Temporarily** activate without touching the bootloader (`switch-to-configuration test`). | ✅ shipped | App: shared deploy pipeline with test action flag (ADR-010). |
| `nod boot [TARGET/GLOB] [--tag] [--role] [--all]` | Register generation as bootloader default **without** immediate live service switch (`switch-to-configuration boot`). | ✅ shipped | App: shared deploy pipeline with boot action flag (ADR-010). |
| `nod build [TARGET/GLOB] [--tag] [--role] [--all] [--builder HOST] [--out-link L]` | Pure compilation of `system.build.toplevel` closures with optional remote builder delegation. | ✅ shipped | App: EvaluatorPort build path (ADR-006, ADR-010). |
| `nod plan [TARGET/GLOB] [--tag] [--role] [--all]` | Dry-run execution plan and closure diffing without performing changes. | ✅ shipped | Read-only App use case over discovery + store diff (ADR-012). |
| `nod rollback [TARGET]` | Revert to previous NixOS generation with automatic state verification. | ✅ shipped | RollbackUseCase + ADR-003 state machine + history store (ADR-013). |

---

## Theme 2 — Flake & Lockfile Management

Keep the input source of truth consistent, inspected, and updated before deployments.

| Command | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod update [INPUTS...]` | Selective or fleet-wide lockfile update with before/after revision and date delta summaries. | ✅ shipped | `UpdateFlakeUseCase` + `FlakePort` / `NixCliFlakeStore` (ADR-014). |
| `nod inputs` | Inspect declared and locked flake input hierarchies, URLs, commits, and follows-mappings. | ✅ shipped | `ListInputsUseCase` + `FlakePort` (ADR-014). |
| `nod metadata` | Inspect flake root path, repository lockfile version, git revision, and input count. | ✅ shipped | `InspectMetadataUseCase` + `FlakePort` (ADR-014). |
| `nod check` | Strict quality-gate runner: `nixfmt` + `deadnix` + `statix`. | ✅ shipped | `CheckUseCase` (ADR-001). |

---

## Theme 3 — Generations & Store Management

Manage store profiles, garbage collection, pre-staging, and deduplication.

| Command | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod generations [TARGET/GLOB] [--tag] [--role] [--all]` | Inspect installed system profile generations, UTC creation dates, active status, and store paths. | ✅ shipped | `ListGenerationsUseCase` + `StorePort` (ADR-015). |
| `nod gc [TARGET/GLOB] [--tag] [--role] [--all] [--keep N] [--older-than X] [--dry-run]` | Remote & local garbage collection with retention rules and dry-run preview. | ✅ shipped | `CollectGarbageUseCase` + `StorePort` (ADR-015). |
| `nod copy [TARGET/GLOB] [--tag] [--role] [--all] [--to URI] [--from URI]` | Pre-stage system closures on remote targets without activating them. | ✅ shipped | `CopyClosureUseCase` + `StorePort` (ADR-015). |
| `nod store optimize [TARGET/GLOB] [--tag] [--role] [--all]` | Hardlink deduplication via `nix-store --optimise`. | ✅ shipped | `OptimizeStoreUseCase` + `StorePort` (ADR-019). |
| `nod cache push [TARGET/GLOB] [--tag] [--role] [--all] [--cache URI]` | Push built system closures to remote binary caches. | ✅ shipped | `PushCacheUseCase` + `StorePort` (ADR-019). |

---

## Theme 4 — Day-2 Operations & Inspection

Interactive management, remote execution, expression evaluation, and fleet orchestration.

| Command | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod ssh [TARGET] [--sudo] [-- <CMD>]` | Open interactive SSH shell or run remote command using resolved credentials. | ✅ shipped | Presentation + App context with resolved SshProfile (ADR-007). |
| `nod exec [TARGET/GLOB] [--tag] [--role] [--all] [--sudo] [-- <CMD>]` | Parallel multi-host remote command runner with concurrency & fail-fast bounding. | ✅ shipped | `ExecFleetUseCase` + SSH transport (ADR-005, ADR-007). |
| `nod eval <EXPR> [TARGET/GLOB] [--tag] [--role] [--all] [--raw] [--json]` | Evaluate Nix configuration attributes directly in host context. | ✅ shipped | `EvalFleetUseCase` + `EvaluatorPort` (ADR-016). |
| `nod repl [TARGET]` | Interactive `nix repl` pre-seeded with `{ flake, host, config, options, pkgs }`. | ✅ shipped | `nod::commands::repl` + Nix CLI (ADR-016). |
| `nod info [TARGET/GLOB] [--tag] [--role] [--all] [--json]` | Comprehensive host dashboard: kernel, uptime, generations, closures, systemd health. | ✅ shipped | `InspectInfoUseCase` + telemetry aggregation (ADR-016). |
| `nod reboot [TARGET/GLOB] [--tag] [--role] [--all] [--strategy S] [--wait]` | Rolling orchestrated host reboots with automatic reachability & health verification. | ✅ shipped | `RebootFleetUseCase` + `DeployerPort::reboot` (ADR-017). |
| `nod dashboard` | Interactive Ratatui TUI with live fleet matrix, detail pane, and audit log stream. | ✅ shipped | `ui::app` event loop with live action dispatch (ADR-009). |
| `nod audit [TARGET] [--limit N] [--json]` | Persistent append-only deployment and rollback audit trail. | ✅ shipped | `AuditLogUseCase` + `JsonAuditStore` (ADR-013). |
| `nod diff [TARGET/GLOB] [--tag] [--role] [--all]` | Package version and systemd unit comparison between live system and flake. | ✅ shipped | `DiffUseCase` + closure extraction (ADR-012). |
| `nod drift [TARGET/GLOB] [--tag] [--role] [--all]` | Detect configuration drift between live closures and repository flake. | ✅ shipped | `DetectDriftUseCase` (ADR-001). |

---

## Theme 5 — Secrets & Security

| Command | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod secrets check [TARGET/GLOB] [--tag] [--role] [--all]` | Pre-flight secret decryptability and recipient verification (sops/age/custom/none). | ✅ shipped | `CheckSecretsUseCase` + `SecretPort` / `PluggableSecretStore` (ADR-018). |
| `nod secrets rekey [TARGET/GLOB] [--tag] [--role] [--all] [--dry-run]` | Fleet-wide age/sops recipient rotation and re-encryption. | ✅ shipped | `RekeySecretsUseCase` + `SecretPort` (ADR-018). |

---

## Theme 6 — Topology Graphs & Inventory Export

| Feature | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod graph [--format mermaid\|dot\|json]` | Render fleet topology diagram and role relationships. | ✅ shipped | `RenderGraphUseCase` + `FleetTopology` (ADR-020). |
| `nod export <ansible\|prometheus\|json>` | Export fleet inventory to Ansible YAML or Prometheus Service Discovery JSON. | ✅ shipped | `ExportInventoryUseCase` + `FleetTopology` (ADR-020). |

---

## Theme 7 — Day-0 Provisioning & Scaffolding

| Feature | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod bootstrap <TARGET> --ip <IP> [--disko] [--no-kexec]` | Bare-metal installer from live ISO using `nixos-anywhere` and `disko`. | ✅ shipped | `BootstrapHostUseCase` + `ProvisionerPort` / `NixosAnywhereProvisioner` (ADR-021). |
| `nod init [DIR] [--template ...]` | Scaffold a new flake repository with `nod.nixosModules.default`. | ✅ shipped | `ScaffoldFlakeUseCase` (ADR-021). |
| `nod iso [TARGET] [--format ...]` | Build bootable installer ISO or disk image for target host. | ✅ shipped | `GenerateIsoUseCase` + `ProvisionerPort` (ADR-021). |

---

## Theme 8 — GitOps & Watch Mode

| Feature | Behavior | Status | Architectural fit |
|---|---|---|---|
| `nod watch [TARGET]` | Live auto-preview: rebuild and diff on file changes. | ✅ shipped | `WatchFlakeUseCase` + `GeneratePlanUseCase` (ADR-022). |
| `nod sync` / `nod daemon` | Pull-based GitOps reconciler; daemon runtime with scheduling, pause/trigger/drain, event journal and control subcommands. | ✅ shipped | `SyncReconcilerUseCase` + `sync_cycle` + `DaemonRuntime` (ADR-028, ADR-048). |

---

## Theme 9 — Performance, Transport & DAG Orchestration

| Feature | Behavior | Status | Architectural fit |
|---|---|---|---|
| TCP Socket Reachability & SSH Multiplexing | Asynchronous TCP connect probes and OpenSSH `ControlMaster` socket reuse. | ✅ shipped | `SshCliDeployer` + `ssh_args` (ADR-023). |
| Single-Batch Flake Evaluation | $O(1)$ single-invocation evaluation of all `nixosConfigurations` via `builtins.mapAttrs` with degraded fallback. | ✅ shipped | `NixCliEvaluator` (ADR-024). |
| DAG Dependency-based Wave Deployments | Topological wave partitioning using Kahn's algorithm over `dependsOn` with cycle detection. | ✅ shipped | `DeploymentPlan` + `DeployFleetUseCase` (ADR-025). |

---

## Theme 10 — Agent & Control Plane

Machine-facing contract, daemon observation/control, MCP adapter and target-side deployment safety.

| Feature / Command | Behavior | Status | Architectural fit |
|---|---|---|---|
| Machine interface & capability catalog (`nod capabilities`, global `--json`/`--json-stream`, exit codes 0–4) | One catalog for CLI/MCP schemas, metadata and annotations; 24 operations, JSON envelopes, deterministic exit codes, schema snapshots and audit v3 (actor/run_id). | ✅ shipped | `application/catalog.rs` + `application/contract.rs` + `application/operations/` + `commands/output.rs` (ADR-047, ADR-051). |
| Daemon runtime & control protocol (`nod daemon status/events/trigger/pause/resume/reload/drain`) | Runtime snapshot with metrics, durable cursor-addressed event journal, pause/trigger/reload/drain semantics, local UDS JSON-RPC 2.0 with peer credentials and SSH bridge. | ✅ shipped | `application/daemon/` + `infrastructure/control/` + `infrastructure/state/event_journal.rs` (ADR-048, ADR-053). |
| MCP adapter (`nod mcp [--flake PATH] [--read-only]`) | Catalog-driven stdio MCP server exposing 23 tools (14 read-only), resources `nod://guide` and `nod://capabilities`, synchronous long-running tools with progress notifications for supplied tokens, no shell/exec tools. | ✅ shipped | `commands/mcp.rs` + `rmcp` adapter over shared operations (ADR-049, ADR-053). |
| Fleet ownership & target-side deployment locks | `/run/nod/deploy.lock` serializes activation, rollback and health verification across manual, agent and daemon deployments; `host.busy` on contention; startup ownership preflight and `daemon_ownership` report. | ✅ shipped | `infrastructure/deployment/host_lock.rs` + lock-aware health + `application/daemon/ownership.rs` (ADR-050, ADR-052). |
| NixOS `nod.daemon` module & endpoint discovery | `options.nod.daemon` renders `systemd.services.nod-daemon` and emits `config.nod.daemon` (`enable`, `socket`, scope, policy/notify/canary options) for inventory queries. | ✅ shipped | `modules/nixos/default.nix` + `DaemonEndpointConfig` in `domain/config.rs` (ADR-050, ADR-052, ADR-053, ADR-054). |
| Governance policy, approvals & plan binding | TOML policy over actors/capabilities/scopes/windows/blast radius; deterministic plan hashes; single-use approvals; actor/run audit v3; daemon policy deferral. | ✅ shipped | `domain/actor.rs`, `domain/governance.rs`, `application/governance.rs`, `infrastructure/state/approval_store.rs`, `commands/approve.rs` (ADR-051). |
| Observability, streaming, metrics & event notify | Operation events, MCP progress, runtime metrics/Prometheus output, dashboard Daemon pane, asynchronous `--event-notify` hook. | ✅ shipped | `application/observability.rs`, `application/daemon/event_bus.rs`, `application/daemon/event_notify.rs`, `src/ui/` (ADR-053). |
| Rollout gates, windows & canary | Policy windows enforced for operations/daemon; canary hold/health promotion gate; abort reason and sync skipped-host mapping; staged promotion from existing primitives. | ✅ shipped | `application/use_cases/deploy_fleet.rs`, `application/use_cases/sync_reconciler.rs` (ADR-054). |
| Provider settings validation & HTTP provider | Core JSON Schema 2020-12 validation; manifest-driven generic HTTP provider package; settings/error/condition mapping and contract tests. | ✅ shipped | `application/provider_settings.rs`, `providers/http/`, `tests/http_provider_contract.rs` (ADR-055). |
| Performance instrumentation & bounded queries | Optional per-host/cycle timing fields; shared bounded map (default 4); parallel fleet status/plan/diff/drift with deterministic order. | ✅ shipped | `application/concurrency.rs`, `application/operations/fleet.rs`, `application/use_cases/generate_plan.rs` (ADR-056). |
| Real NixOS VM verification | `module-eval`, `vm-daemon`, `vm-fleet` and `providers` checks using `pkgs.testers.nixosTest`; real systemd/socket/SSH/Nix path with documented simulated parts and limits. | ✅ shipped | `tests/nixos/`, `flake.nix` (ADR-057). |