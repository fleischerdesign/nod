# Specification: Day-0 Scaffolding, Templates & ISO Generation (`nod init`, `nod iso`)

## Status
Updated (ADR-021; refined by ADR-063 and ADR-067)

## Motivation
Provide repository scaffolding and bootable installation media locally, while
node installation, enrollment-token delivery and rescue stay out of band.
Bare-metal provisioning via SSH (`nod bootstrap`, `nixos-anywhere`, `disko`)
was removed with the SSH migration: every managed machine runs the unified
node runtime, and installing/starting that runtime or rescuing an unreachable
node is not a nod transport.

## Acceptance Criteria

### AC1: Repository Scaffolding (`nod init`)
- `nod init [DIR] [--template SELECTOR] [--name NAME]` creates a valid Nix
  flake with `flake.nix`, `.nod.toml`, and `hosts/` templates.
- Built-in templates are `minimal`, `fleet` and `server` (default
  `minimal`). A selector may also be a template directory path containing
  `flake.nix`, or a named template directory under `$NOD_TEMPLATE_DIR`,
  `$XDG_CONFIG_HOME/nod/templates` or `~/.config/nod/templates`.
- Scaffolded output matches the current schema: flake host metadata uses
  open `config.nod.roles` lists and tags (no `role = "server"`, no `[nod]`
  section, no SSH settings), and `.nod.toml` uses `[defaults]`/`[fleet]`
  sections that parse with `TomlConfigStore`.
- It must refuse to overwrite non-empty directories (ignoring `.git`).

### AC2: Installation Media Generation (`nod iso`)
- `nod iso [TARGET] [--format iso|raw-efi|qcow2] [--flake PATH]` evaluates
  the target host's installer image configuration locally through the ISO
  builder port and builds the bootable image.
- `--format` is matched strictly (lowercase) and maps to the host's NixOS
  build attribute: `iso` builds `config.system.build.isoImage`, `raw-efi`
  builds `config.system.build.raw` and `qcow2` builds
  `config.system.build.qcow` (the `nixos-generators` conventions). An
  unsupported format fails with a typed configuration error listing the
  supported formats before `nix` is invoked, not as a generic build failure.
- When `--json` is provided, it outputs the result envelope with the built
  image/store path information; it is a CLI-only leaf (not a catalog
  operation, not MCP-exposed) and policy-classified as `cli_iso`.
- The self-installing device image module (`nod.deviceImage`, layout v1,
  ADR-096) owns `system.build.raw`/`config.system.build.qcow` when enabled and
  produces the installer medium. `nod iso` does not refuse `raw-efi`/`qcow2`
  before building (M1.1 and `nixos-generators` compatibility remain); if the
  build fails and the host has `deviceImage.enable = false` it adds the hint
  `set nod.deviceImage.enable = true or provide your own image module`.
  `--format iso`/`isoImage` is unchanged. See
  [device images and profiles](device-images-and-profiles.spec.md) and
  [ADR-096](../adr/096-self-installing-device-image.md).

### AC3: Bootstrap and Rescue Are Out of Band
- `nod bootstrap`, `--disko`, `--no-kexec`, `ProvisionerPort` bootstrap and
  `nixos-anywhere` integration do not exist.
- Installing the node runtime (NixOS module/image/installer/console),
  delivering one-time enrollment tokens and rescuing an unreachable node are
  external operator actions; external SSH for rescue is allowed but is not a
  nod adapter.
- The self-installing device image (ADR-096) keeps disk installation out of
  the Rust `nod` command: building the medium is a NixOS module output and
  wiping/formatting happens only in the installer that runs on the target when
  the medium boots (with explicit confirmation or the configured unattended
  setting). `nod iso` only builds images; it never writes to a disk or target
  device. Enrollment remains out of band (M2.2 owns phase 3b tokens).

### AC4: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
