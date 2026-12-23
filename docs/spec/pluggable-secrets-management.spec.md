# Specification: Pluggable Secret Verification and Fleet Rekeying (`nod secrets`)

## Status
Updated (ADR-018; refined by ADR-063)

## Motivation
Provide operators with pre-flight secret verification and fleet rekeying
tools across NixOS setups without a closed vendor list in the core. Secret
backends are open descriptors resolved from built-ins, configuration and
provider manifests.

## Acceptance Criteria

### AC1: Open Secret Backend Descriptors
- `SecretBackendId` is an open validated identifier (non-empty, trimmed,
  max 128 characters, no whitespace/control characters) with a `none`
  sentinel used when no descriptor matches.
- `SecretBackendDescriptor` is data: `detection_paths`/`secret_globs`
  (relative to the flake root), `check_command`/`rekey_command` argv
  templates (`{file}` substituted with the secret path), inherited `env`
  names and opaque `settings`.
- Built-in descriptors for `sops` and `agenix` are ordinary descriptors in
  infrastructure (sops: `.sops.yaml`/`secrets`, sops globs and commands;
  agenix: `secrets.nix`/`secrets`, age globs and commands). They are not a
  domain vendor enum.
- Descriptors are merged in order: built-ins, `.nod.toml`
  `[secrets.backends.<id>]`, provider manifest `secret_backends`, then
  explicit overrides; later entries with the same id replace earlier ones.

### AC2: Pre-Flight Secret Verification (`nod secrets check`)
- `nod secrets check [TARGET/GLOB]` resolves target hosts matching the
  standard selector criteria (`[TARGET]`, `--tag`, `--role`, `--all`).
- The first descriptor whose detection path/glob matches the flake is the
  active backend; no matching descriptor reports `none` with zero secrets and
  `valid: true`.
- Secret files are discovered by the descriptor's `secret_globs`. The
  `check_command` is executed per file with `{file}` replaced and named env
  passed; a failing command marks the report invalid with its error detail.
- It is a CLI-only leaf (not a catalog operation/MCP tool) classified as
  `cli_secret` with `read_only` effect in the CLI policy table.
- When `--json` is provided, output is valid JSON mapped per host.

### AC3: Fleet Secret Rekeying (`nod secrets rekey`)
- `nod secrets rekey [TARGET/GLOB]` detects the backend like `check` and
  executes `rekey_command` per discovered secret file with `{file}` replaced.
- `--dry-run` lists the files that would be rekeyed without modifying disk.
- By default a `.bak` backup copy is created unless `--no-backup` is passed.
- A descriptor without a rekey command reports an error (`ok: false`); a
  failing rekey command returns partial `files_rekeyed` and the error.
- It is policy-classified as `cli_secret` (`state_changing`; `read_only`
  with `--dry-run`).

### AC4: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
