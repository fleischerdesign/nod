# Specification: Store Optimization & Binary Cache Push (`nod store optimize`, `nod store push`)

## Status
Approved (ADR-019); refined by ADR-072 (namespace cache engine and
`nod cache push`). See
[cache-engine-and-http.spec.md](cache-engine-and-http.spec.md) and
[ADR-072](../adr/072-cache-engine-chunks-index-and-nix-http.md).

## Motivation
Equip operators with tools to optimize disk space via Nix store hardlink deduplication across the fleet, and push compiled system closures to remote binary caches.

## Acceptance Criteria

### AC1: Store Hardlink Optimization (`nod store optimize`)
- `nod store optimize [TARGET/GLOB]` must resolve target hosts matching standard selector criteria (`[TARGET]`, `--tag`, `--role`, `--all`).
- It must run `nix-store --optimise` or `nix store optimise` locally or on the target node through the node protocol.
- When `--json` is provided, output must be valid JSON mapped per host.

### AC2: Remote Binary Cache Push (`nod store push`)
- `nod store push [TARGET/GLOB]` must compile the target host closure and push it to the configured or `--cache <URI>` destination. The local namespace cache push operation is the separate catalog capability `cache.push` / `nod cache push --path PATH [--closure]` (ADR-072).
- It routes to the target's local `exec.store` `push_cache` capability when remote (node protocol), not SSH.
- When `--cache` is omitted, it falls back to the target host's `config.nod.build.substituters` (first entry); there is no `config.nod.build.cache` field. When neither is present it fails with a config error.
- When `--json` is provided, output must be structured JSON reporting the pushed closures.
- The CLI leaf is policy-classified as `cli_store` (`state_changing`; `read_only` with `--dry-run`).

### AC3: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
