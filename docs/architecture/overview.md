# nod — Architecture Overview

> **Status:** Current — this document describes the Hexagonal / Clean Architecture layout implemented by `nod` v2/v3. See the ADRs under [`../adr`](../adr) for individual decisions and [`../spec`](../spec) for behavior specifications.

## Purpose

`nod` is the **Nix Orchestration & Deployment Engine**. Given a Nix flake, it discovers `nixosConfigurations` host entries, evaluates them to store closures, transfers and switches configurations on local or remote machines, verifies the result, and reports status. The architecture keeps the *deployment policy logic* independent from the *mechanical details* of running Nix commands, SSH, or parsing config, so the engine is testable in isolation and adapters can be swapped without touching domain logic.

## Layer Map

```
┌─────────────────────────────────────────────────────────────────────┐
│                         PRESENTATION                                 │
│                                                                     │
│   CLI (clap)          TUI (ratatui)      Telemetry (tracing)        │
└──────────────────────────────┬──────────────────────────────────────┘
                               │  calls
                               ▼
┌─────────────────────────────────────────────────────────────────────┐
│                         APPLICATION                                  │
│                                                                     │
│   Use Cases (deploy, rollback, sync, provider reconcile, health, audit) │
│   Typed operations (application/operations) shared by CLI/MCP/daemon    │
│   Governance (policy, approvals, plan digests) & observability events   │
│   AppContext   ← dependency-injection container resolving               │
│                  AppServices & Ports                                    │
│   DeploymentStateMachine (see ADR-003)                                  │
│   FleetRollout / RolloutStrategy (see ADR-005)                          │
│   Bounded concurrency helper (application/concurrency.rs)               │
│   Daemon runtime, event bus, metrics, ownership preflight (ADR-048+)    │
└──────────────────┬───────────────────────┬──────────────────────────┘
                   │ (port)               │ (port)
                   ▼                       ▼
┌─────────────────────────────────────────────────────────────────────┐
│                         DOMAIN CORE                                  │
│                                                                     │
│   Entities & Value Objects                                          │
│     Host, SshProfile, DeploymentState, FlakeReference, Actor,        │
│     PolicyDocument, PlanDigest, Event, RuntimeSnapshot, ScopeSummary │
│   Ports (interfaces)                                                │
│     EvaluatorPort, DeployerPort, ConfigSource, ApprovalStorePort,   │
│     AuditStorePort, EventSink/EventLogPort, DaemonControlPort,      │
│     HealthCheckPort, MachineClock                                   │
│                                                                     │
│        ↻ NO dependencies: pure Rust types + thiserror domain errors │
└──────────────────┬───────────────────────┬──────────────────────────┘
                   │ (implemented by)      │ (implemented by)
               ▼                           ▼
┌─────────────────────────────────────────────────────────────────────┐
│                       INFRASTRUCTURE                                 │
│                                                                     │
│   NixCliEvaluatorAdapter     (Nix CLI)                               │
│   SshDeployerAdapter         (SSH transport)                         │
│   LocalDeployerAdapter       (local sudo switch-to-configuration)    │
│   TomlConfigSource + FlakeConfigSource  (config)                     │
│   JsonStorage / StoreAdapter (storage/closure store)                 │
│   PingHealthProbe, SshHealthProbe      (health checks)               │
└─────────────────────────────────────────────────────────────────────┘
```

## Layers

### Presentation

The outermost shell. Translates user intent into application-layer use cases and formats the results back.

| Sub-system  | Responsibility                                              |
|-------------|-------------------------------------------------------------|
| **CLI**     | Parses `clap` command structure (`switch`, `check`, `status`, `diff`, `rollback`, `dashboard`), global `-v/--verbose`, `-q/--quiet`, and constructs the `AppContext`. |
| **TUI**     | Ratatui dashboard/widgets for fleet management; reserved for the full-screen interactive view. |
| **Telemetry**| OpenTelemetry tracing + `EnvFilter`; instrumentation observed at layer boundaries. |

The Presentation layer **must not** import Infrastructure adapters or Domain internals directly — it asks the Application layer for a resolved `AppContext`.

### Domain Core (pure Rust)

The innermost, dependency-free layer. It contains:

- **Entities** — long-lived stateful objects: `HostEntity`, `HostRole`.
- **Value objects** — immutable, structural: `SshProfile`, `ActiveClosure`, `ConfigError`/typed-error types, deployment transition guards.
- **Ports** — the interfaces the outside world must satisfy so Domain/Application never depend on an external tool:
  - `EvaluatorPort` — discover hosts, build a toplevel closure.
  - `DeployerPort` — reachability probe, deploy-and-activate, rollback. Transport methods take the resolved `&SshProfile` alongside the host (ADR-007).
  - `ConfigSource` — supply resolved configuration for a host.
  - `HealthCheckPort` — verify a live system after activation.

Domain Core has **zero imports from Infrastructure, Application, or Presentation.** Its only external dependency is `serde`/`thiserror`-style type definitions — and those are treated as part of the type system, not a policy leak.

### Application (use cases + AppContext)

The Application layer is where **orchestration lives**: it owns the *policy* (which hosts, in which order, with which concurrency and error-recovery, how to sequence the deployment state machine) but *not* the mechanics.

- **AppContext** — a dependency-injection container. `main` (Presentation) is the **single composition root**: it builds the context through one factory, `wiring::production(flake_path, cli_overrides)` in `src/commands/wiring.rs` (see ADR-008), which constructs the evaluator, both deployers, and the `TomlConfigStore` (bound as `ConfigStorePort`). Commands no longer construct `AppContext` or the store themselves; they accept a resolved context and bind optional services (e.g. `audit`'s `AuditStorePort`) at an explicit call site.
- **Effective flake root** — every command resolves the flake path for the run through the single `effective_flake` cascade in `src/infrastructure/config/toml_config.rs`: explicit CLI `--flake` > `[defaults].flake` of the nearest `.nod.toml` (walked up from the invocation cwd; relative values resolve against the config file's directory) > the working directory. `drift`/`audit`/`ssh` expose `--flake` like all other flake-scoped commands. No `flake` option exists in `config.nod` — the flake location is a Nix-side input, so the NixOS module deliberately stays out of that chicken-egg.
- **Effective profile flow** — the resolved `SshProfile` is an explicit argument to the deploy port (ADR-007). The caller obtains it via `ConfigStorePort::resolve(host)` / `AppContext::resolved_profile(host)`; the transport adapters are dumb transports that consume only the passed profile instead of re-deriving a primitive one. `ssh`/`exec` now bind a config store, so resolved connection settings are honoured on those paths.
- **Centralized target resolution** — `resolve_targets` + `DefaultScope` in `application/selection.rs` implement the shared ADR-006 target-selection idiom at one call site per command (ADR-008): deploy/exec default to `DefaultScope::Local`, `status` to `DefaultScope::All`, and `select_exact_one` stays the single-host gate for `rollback`/`ssh`.
- **Use cases** — application use cases under `application/use_cases/` express *"what should happen"* and delegate mechanical steps to the resolved port implementations. The catalog operations in `application/operations/` compose those use cases for the CLI, MCP and daemon adapters; governance (`application/governance.rs`), observability (`application/observability.rs`) and bounded concurrency (`application/concurrency.rs`) are shared application services.

Application depends on Domain Core *only through ports*, and is independent of any concrete adapter.

### Infrastructure (adapters)

Concrete implementations of the Domain ports. Each wraps a particular external mechanism behind a port so the rest of the engine stays tool-agnostic:

| Port          | Adapter(s)                        | Backing            |
|---------------|-----------------------------------|--------------------|
| Evaluator     | `NixCliEvaluatorAdapter`           | `nix eval`, `nix build` CLI |
| Deployer      | `SshDeployerAdapter`               | SSH (`ssh`, `nix copy`) |
| Deployer      | `LocalDeployerAdapter`            | `sudo switch-to-configuration` |
| Config        | `ConfigAdapter` (see ADR-004)      | `.nod.toml` → flake metadata → defaults |
| Storage       | `StoreAdapter`                     | local closure store / store paths |
| HealthCheck   | `PingHealthProbe`, `SshHealthProbe`| reachability + service probes |

The `SshDeployerAdapter` vs `LocalDeployerAdapter` split removes the local-vs-SSH branching that used to be baked into a single deployer (see `src/infrastructure/tokio_ssh.rs` in the current tree) — each host resolves through its own deployer by *where its activation runs* (`HostEntity::activation_executes_locally`, ADR-026), which is not the same question as whether the host *is* this machine (`HostEntity::is_self`).

## Data Flow

A canonical `switch` flow over the layers, tracing one host from CLI to verified:

```
Presentation (CLI)
   │  parse(clap) → build AppContext
   ▼
Application (SwitchUseCase)
   │  AppContext.resolve(Evaluator)          → Domain Validator (port)
   │  hosts = evaluator.discover(flake)    → Domain HostEntity list
   │  state advance: Prepped → Evaluating
   │  closure = evaluator.buildToplevel(flake, host)
   │  state Evaluating → Building
   │  DeployerPort (Local or Ssh)
   │     deploy_and_activate(host, closure)
   │  state Building → Transferring → Switching
   │  verify(host) → HealthCheckPort
   │  state Verifying → Completed   (else → Rollback)
   │  trace: emit completed/rolled-back metric
   ▼
Infrastructure (adapter) → external Nix/SSH/local OS
   ▼
Development/diagnostic output via Presentation + structured telemetry
```

### Dependency Direction & The Rule

- Dependencies point **inward**: Presentation → Application → Domain. Conversation never goes outward from Domain.
- Infrastructure **implements** the outward-facing ports defined by Domain; it is *depended on* by the Application only through those ports.
- The rule: **"no source dependency may cross a layer boundary toward the center."** Enforcement is manual today (module discipline) and is reinforced by the typed error seam (every adapter returns port-shaped `NodError`).

## Module Layout

```
src/
├── domain/               # Domain core — pure
│   ├── *.rs              # entities, value objects, governance, events, errors
│   └── ports/            # EvaluatorPort, DeployerPort, ConfigSource,
│                         # ApprovalStorePort, EventSink, DaemonControlPort, ...
├── application/
│   ├── context.rs        # AppContext (DI container)
│   ├── catalog.rs        # single capability catalog
│   ├── contract.rs       # envelopes, errors, stream lines
│   ├── governance.rs     # policy/plan/approval enforcement
│   ├── observability.rs  # operation events
│   ├── concurrency.rs    # bounded parallel map
│   ├── operations/       # typed operations shared by CLI/MCP/daemon
│   ├── daemon/           # runtime, event bus, notify, ownership preflight
│   └── use_cases/        # deploy, rollback, sync, reconcile, health, audit, ...
├── infrastructure/       # adapters: nix, deployment, control, config, state,
│                         # provider, git, identity, storage, health
├── config/options.rs     # clap CLI surface
├── commands/             # presentation glue (CLI commands)
├── ui/                   # Ratatui dashboard
└── main.rs
```

The flat top-level module tree (`domain/`, `application/`,
`infrastructure/`, `config/`, `commands/`, `ui/`) is the current layout.

## Related Documents

- ADR-001 — Hexagonal Architecture (`../adr/001-hexagonal-architecture.md`)
- ADR-002 — Typed Error hierarchy (`../adr/002-typed-errors.md`)
- ADR-003 — Deployment State Machine (`../adr/003-deployment-state-machine.md`)
- ADR-004 — Configuration Hierarchy (`../adr/004-configuration-hierarchy.md`)
- ADR-005 — Fleet Concurrency (`../adr/005-fleet-concurrency.md`)
- ADR-006 — Unified Target Selection (`../adr/006-unified-target-selection.md`)
- ADR-007 — Effective Connection Profile (`../adr/007-effective-connection-profile.md`)
- ADR-008 — Single Composition Root & Centralized Target Resolution (`../adr/008-composition-root.md`)
- ADR-047 — Machine Interface Contract (`../adr/047-machine-interface-contract.md`)
- ADR-048 — Daemon Runtime and Control Protocol (`../adr/048-daemon-runtime-and-control-protocol.md`)
- ADR-049 — MCP Adapter (`../adr/049-mcp-adapter.md`)
- ADR-050 — Fleet Ownership and Deployment Locks (`../adr/050-fleet-ownership-and-deployment-locks.md`)
- ADR-051 — Governance Policy, Approvals and Actor Audit (`../adr/051-governance-policy-approvals-and-actor-audit.md`)
- ADR-052 — Enforceable Daemon Ownership (`../adr/052-enforceable-daemon-ownership.md`)
- ADR-053 — Observability, Streaming, Metrics and Event Notify (`../adr/053-observability-streaming-metrics-and-event-notify.md`)
- ADR-054 — Rollout Gates, Maintenance Windows and Canary (`../adr/054-rollout-gates-maintenance-windows-and-canary.md`)
- ADR-055 — Provider Settings Validation and HTTP Provider (`../adr/055-provider-settings-validation-and-http-provider.md`)
- ADR-056 — Performance Instrumentation and Bounded Parallel Queries (`../adr/056-performance-instrumentation-and-bounded-parallel-queries.md`)
- ADR-057 — Real NixOS VM Verification (`../adr/057-real-nixos-vm-verification.md`)
- Gherkin / foundation spec (`../spec/foundation.spec.md`)