# Specification: Fleet Topology Graph & Inventory Exporters (`nod graph`, `nod export`)

## Status
Approved (ADR-020; refined by ADR-063: open format registry)

## Motivation
Provide operators with topology visualization (`nod graph`) and standard
inventory exports (`nod export`) through an open format id registry, keeping
the domain free of renderer logic.

## Acceptance Criteria

### AC1: Open Format Selection
- `FormatId` is a validated open identifier (trimmed, non-empty, max 64
  characters, no whitespace/control characters, lowercased).
- Built-in renderers are registered in `TopologyRendererRegistry` under
  `mermaid`, `dot`, `json`, `ansible` and `prometheus`. The registry can
  register new ids and rejects duplicates.
- An unknown format id is a typed configuration error naming the registered
  formats; the domain holds only pure `FleetTopology`/`FleetNode` data.

### AC2: Topology Graph Rendering (`nod graph`)
- `nod graph` discovers fleet hosts from the flake.
- `--format mermaid` emits a valid Mermaid `graph TD` block showing hosts,
  tags, roles, and architectures.
- `--format dot` emits a valid Graphviz `digraph` definition.
- `--format json` emits structured JSON topology.
- `nod graph` is a CLI-only leaf, policy-classified as `cli_graph` (read-only)
  and not a catalog/MCP operation.

### AC3: Inventory Export (`nod export`)
- `nod export ansible` generates a valid Ansible YAML inventory grouping hosts
  by role and tag.
- `nod export prometheus` generates a valid Prometheus HTTP/File Service
  Discovery JSON format mapping `__address__` (port 9100) and labels.
- `nod export json` emits raw fleet configuration metadata.
- `nod export` is a CLI-only leaf, policy-classified as `cli_export`
  (read-only) and not a catalog/MCP operation.

### AC4: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Format verified by `cargo fmt --check`.
