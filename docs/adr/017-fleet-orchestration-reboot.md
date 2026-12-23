# ADR-017: Fleet Orchestration Reboot

> **Historical note (I9):** The `history.json` path and SSH reboot execution
> below were replaced by the signed audit chain (ADR-061) and the local
> `exec.activate` reboot action routed over the node protocol (ADR-067). (`nod reboot`)

> **Historical note (I8):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context.

## Context
After system deployments and kernel/driver upgrades (as surfaced by `nod info`'s `reboot pending` indicator), operators need an orchestrated, safe reboot workflow across one or more fleet hosts:
1. Orchestration: Ability to reboot hosts according to rollout strategies (`batch`, `canary`, `all`) with concurrency bounding to avoid simultaneous fleet outages.
2. Verification: Automatic polling after reboot command issuance until the node drops connection and comes back online with active SSH and healthy systemd status.
3. Resilience: Graceful handling of SSH socket termination on remote reboot (`EXIT_SSH_DISCONNECT` / code 255).
4. Auditability: Persistent audit recording of reboot events in `~/.local/share/nod/history.json`.

## Decision
1. **Domain Extensions**:
   - `DeployerPort::reboot(host: &HostEntity, profile: &SshProfile) -> Result<(), NodError>`
   - `RebootOptions`, `RebootOutcome`, `RebootSummary`.
2. **Infrastructure Adapters**:
   - `LocalDeployer::reboot`: spawns `sudo reboot` or `systemctl reboot`.
   - `SshCliDeployer::reboot`: runs `sudo reboot` over SSH, explicitly treating network socket disconnect as successful launch.
3. **Application Use Case**:
   - `RebootFleetUseCase`: drives progressive multi-host reboot pipelines with health-poll loop and timeout monitoring.
4. **Presentation Layer**:
   - `src/commands/reboot.rs` (`nod reboot [TARGET/GLOB] [--tag] [--role] [--all] [--strategy STRATEGY] [--batch-size N] [--concurrency N] [--no-wait] [--timeout SECS]`).

## Consequences
- **Positive**: Zero-downtime rolling reboots across fleet clusters.
- **Positive**: Automated confirmation that nodes successfully recover and enter a healthy operational state.
- **Positive**: Cohesive integration with the existing `DeployerPort`, `HealthCheckerPort`, and `AuditStorePort`.
