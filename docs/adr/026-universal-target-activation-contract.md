# ADR-026: Universal Target Activation Contract (Heterogeneous & Agentless Target Orchestration)

> **Historical note (I8):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context.

## Status
Accepted (target-state for `nod v2.x`)

## Context
Historically, `nod` exclusively evaluated and deployed NixOS configurations (`flake#nixosConfigurations.<name>`) by copying system toplevel closures over SSH and invoking `switch-to-configuration`.

However, real-world infrastructure fleets are inherently heterogeneous:
1. **Agentless Network & Embedded Devices**: Routers (e.g. AVM FRITZ!Box via TR-064 SOAP/HTTPS API), Microcontrollers (ESPHome OTA), and Managed Switches have limited flash/RAM and cannot run full NixOS, yet their desired configuration state is compiled declaratively in Nix.
2. **Cloud & Edge API Targets**: DNS zones (Cloudflare, Route53), Kubernetes clusters (Helm/ArgoCD), and Cloud Ingress endpoints reconcile their state through API calls driven by Nix derivations.
3. **Non-NixOS Operating Systems**: macOS workstations running `nix-darwin` and standalone `home-manager` configurations on generic Linux distributions require orchestration without a full NixOS module system.

Forcing non-NixOS targets into `nixosConfigurations` introduces artificial coupling and heavy evaluation overhead. To serve the wider Nix and open-source community with academic rigor, `nod` must establish an entirely agnostic, first-class target orchestration protocol.

## Decision

### 1. The Universal Activation Protocol (`nodTargets`)
Introduce a first-class, top-level flake output: `nodTargets.<name>` alongside `nixosConfigurations.<name>`.

A target in `nodTargets` is either a direct derivation or an attribute set adhering to the target schema:
```nix
nodTargets.<name> = {
  # Classification & Unified Target Selection metadata (ADR-006)
  role = "router";          # desktop | notebook | server | router | embedded | cloud
  tags = [ "network" ];     # operator-assignable tags for --tag filtering
  targetHost = "10.10.10.1";# optional target IP or FQDN for reachability probing

  # Target execution modality
  targetType = "agentless"; # "agentless" (default) | "remote" | "nixos"

  # The immutable buildable artifact
  package = pkgs.writeShellApplication {
    name = "activate-${name}";
    text = ''
      # Idempotent reconciliation logic
    '';
  };
};
```

### 2. Target Modalities (`TargetKind`)
In the domain model (`HostEntity`), introduce `TargetKind`:
- `TargetKind::Nixos`: Full NixOS closure. Evaluated via `nixosConfigurations.<name>.config.system.build.toplevel`, deployed via `switch-to-configuration`.
- `TargetKind::Agentless`: Declarative reconciliation package. Evaluated via `nodTargets.<name>.package`, built on the operator machine, and executed locally against target APIs (TR-064, REST, Cloudflare, etc.).
- `TargetKind::RemoteScript`: Package closure copied to `targetHost` via SSH and executed remotely.

### 3. Hexagonal Architecture Alignment
- **Domain (`EvaluatorPort`)**: `discover_hosts` queries both `nixosConfigurations` and `nodTargets`, merging them into a unified `Vec<HostEntity>`.
- **Domain (`DeployerPort`)**: Dispatches to the appropriate deployer adapter based on `target_kind` (`SshCliDeployer`, `LocalDeployer`, or `AgentlessDeployer`).
- **Application (`DeploymentStateMachine`)**: The universal state machine (Evaluating $\to$ Building $\to$ Staging $\to$ Switching/Activating $\to$ Verifying) executes identically for all targets, ensuring full consistency in concurrency, canary rollouts, TUI dashboard metrics, and JSON audit logging.

## Consequences

### Positive
- **100% Agnostic**: Zero hardcoded strings or vendor-specific logic in `nod`.
- **Extensible & SOLID**: Open to any target type (Darwin, Home-Manager, Routers, Cloudflare, Kubernetes) without source modifications (Open/Closed Principle).
- **Zero-Friction UX**: Unified CLI grammar: `nod switch <target>`, `nod status`, `nod diff` seamlessly manage both NixOS servers and agentless infrastructure.
- **Backward Compatible**: Existing `nixosConfigurations` continue to work with zero changes.

### Negative / Trade-offs
- Discovery requires querying two flake output attributes (`nixosConfigurations` and `nodTargets`). Efficient batch evaluation mitigates overhead.

## Amendment (2026-09-21): a closure is declared, not assumed

`TargetKind` answers *how* a target is activated. It never answered *whether there is
anything to activate* - and conflating the two is what made `nod drift` report every
inventory target as drifted. The router, the access point and the six relays are members
of the fleet that nod tracks for reachability; their activation belongs to their own
reconcilers (`fritzbox-sync`, `tplink-ap`, ESPHome). They declare no closure, so a command
that builds or compares closures has nothing to compare.

- **Domain**: `HostEntity::closure_attr` carries the flake attribute a target's closure
  comes from, `None` when the target declares none, and `HostEntity::has_closure()` is the
  one definition of the question. Discovery resolves the attribute once, inside the
  expression that already knows whether a name is a `nixosConfigurations` host or a
  `nodTargets` entry; `build_toplevel` consumes it instead of probing the flake per build,
  and refuses audibly if it is ever handed a target without one.
- **Application**: `TargetRequirement` (`Closure` | `Reachability`) is *stated by the
  caller* and applied inside `resolve_targets`, so no lifecycle command can forget it.
  What a requirement excluded is named via `report_skipped_targets`, because a skip the
  operator cannot see is indistinguishable from a lost fleet member.
- **Invariant**: a `Nixos` and an `Agentless` target both declare a closure; an
  inventory target declares none. `HostEntity::new` defaults to declaring one, matching
  `TargetKind::default()`.

## Amendment (2026-09-21, second): identity is not modality

A target answers three separate questions, and one boolean was carrying two of them:

| Question | Where it lives now |
|---|---|
| *Is this target the machine nod runs on?* | `HostEntity::is_self`, written once, from name equality |
| *Does its activation execute on this machine?* | derived: `TargetKind::activation_executes_locally()` (`Agentless`) |
| *What does the caller need from it?* | `TargetRequirement` (`Closure`, `Reachability`, `Shell`, `RunningSystem`) |

The two were conflated: discovery marked every agentless target `is_local = true` because its
reconciler runs here, and every reader that meant *is this machine* then believed it - it read
`/run/current-system` of the operator's machine as a device's generation (`drift` reported nine
false alarms), and `nod ssh <device>` / `nod exec <device>` ran the command on the operator's
machine under the device's name. The flag is now `is_self` with a single writer, the modality
answers the deployment dispatch (`deployer_for`, `store_for`), and the command layer refuses a
target that cannot satisfy its requirement instead of quietly choosing a local path.

Selection gained the `Shell` requirement for that reason, and the ADR-006 axes became a struct
(`TargetAxes`): four of them have the same type, so a caller that swapped two would have compiled.
The filter is enforced in `selection::resolve_targets`, the naming of what it excluded lives where
presentation does (`commands::targets::select`), and every command goes through that one function.
