# AGENTS.md — nod (Universal Nix Orchestration & Deployment Engine)

## Tech Stack & Tooling
- **Language**: Rust (Edition 2021, Library + Binary Crate), Tokio Async Runtime
- **CLI & TUI**: Clap 4.5 (derive), Ratatui 0.26 + Crossterm 0.27
- **Nix Module**: `modules/nixos/default.nix` exported via `flake.nix`

## Essential Commands (Quality Gate)
- **Test**: `cargo test` (Must pass 100%, 0 failures)
- **Linter**: `cargo clippy --all-targets -- -D warnings` (Strict zero-warning policy)
- **Format**: `cargo fmt --check`
- **Build**: `nix build` or `cargo build`

## Architecture Invariants (Non-Negotiable)
1. **Hexagonal Architecture (Clean / 4 Layers)**:
   - `domain/`: Pure business logic, entities, value objects, SPI port traits. ZERO I/O or subprocess dependencies.
   - `application/`: Use cases, pipeline state machine, target selection, and `AppContext` (DI container).
   - `infrastructure/`: Adapters implementing ports (`nix/`, `deployment/`, `config/`, `health/`, `storage/`).
   - `commands/` & `ui/`: Presentation layer; wires `AppContext` to CLI commands and TUI.
2. **Error Handling**: Use strongly typed `thiserror` enums (`NodError`) in domain/app layers. No opaque `anyhow!` in core.
3. **Configuration Cascade**: CLI Flags > `.nod.toml` > Flake (`config.nod.*`) > System Defaults.
4. **Universal Target Selector**: All host commands use `TargetSelection::select` (`[TARGET/GLOB] [--tag] [--role] [--all]`).

## Control Plane & Agent Interface
- ADRs 047–050 are binding for machine-facing changes: the capability catalog and envelopes/exit codes, daemon runtime and control protocol, MCP adapter, and fleet ownership/deployment locks.
- `application/catalog.rs` is the single source of truth for CLI/MCP operation metadata, schemas and annotations; change operations there and in `application/operations/`, never in a second tool list.
- Keep vendor/agent-specific logic out of `domain/` and `application/`; `commands/mcp.rs` is a thin catalog-driven adapter over the same typed operations as the CLI.
- When contract DTOs change, regenerate schema snapshots with `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots` and commit `docs/reference/schemas/`.
- `docs/agent-guide.md` is embedded in the binary and served as `nod://guide`; keep it self-contained and accurate.
- MCP exposes no shell/exec/ssh/repl/dashboard tools. Iroh (node protocol) is the only remote transport; there is no TCP listener.

## Commit & PR Conventions
- Conventional Commits: `feat(...)`, `fix(...)`, `refactor(...)`, `docs(...)`, `test(...)`.
- Co-locate specifications in `docs/spec/<feature>.spec.md` and ADRs in `docs/adr/`.