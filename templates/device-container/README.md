# nod device-container template

Greenfield NixOS container device managed with nod intents.

- `nod/loader.nix` is the vendored intent loader v1 (pure Nix builtins + lib).
- `nod/intents/<id>.json` holds typed intent data over `nod.deviceProfile`.
- `flake.nix` wires the loader into `nixosConfigurations.device` with the
  anchor `(import ./nod/loader.nix { system = "device"; })`.
- `.nod.toml` enables the off-by-default configuration layer for this repo.

The hand-written base leaves `nod.deviceProfile` disabled; intents enable and
configure it. Use `nod config set`, `nod config add`, `nod config override`,
`nod config retract`, or `nod config propose --file changes.json`, then
`nod config check --full` to prove the change. Plain `nix build` works without
nod installed.

Literal intent values are stored in the world-readable Nix store. Never put
secret values in intents; use runtime path strings (for example
`registryAuth.passwordFile`) and your secret backend.

The enrollment `profile` reference stays opaque; generation/resolution is
CFG-3/M3.1.
