//! Deployer port: reachability probing, activation, rollback and health.

use async_trait::async_trait;
use std::path::{Path, PathBuf};

use crate::errors::NodError;
use crate::health::{DeploymentReport, HealthVerdict};
use crate::host::HostEntity;

/// Deploys (and when requested, rolls back) a host configuration.
///
/// The application routes this port to the local provider for this machine
/// (and locally activated device modalities) or to the capability router's
/// remote node peer. Implementations own their transport and target lock.
#[async_trait]
pub trait DeployerPort: Send + Sync {
    /// Probes host reachability through the target's `exec.probe` capability.
    async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;

    /// Resolves the host's currently-active system closure, or `None` when the
    /// host has no live closure attached (drift-detection seam).
    async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;

    /// Transfers the closure (when needed) and activates the new system
    /// configuration. `action` is the switch-to-configuration subcommand:
    /// `switch`, `test` or `boot`. The returned report carries what
    /// verification concluded; activation failures stay errors.
    async fn deploy_and_activate(
        &self,
        host: &HostEntity,
        closure: &Path,
        action: &str,
        verbose: bool,
    ) -> Result<DeploymentReport, NodError>;

    /// Previews what activating `closure` would change on `host` without
    /// activating anything. Adapters that have no preview return `Ok(None)`.
    async fn activation_preview(
        &self,
        host: &HostEntity,
        closure: &Path,
    ) -> Result<Option<String>, NodError> {
        let _ = (host, closure);
        Ok(None)
    }

    /// Reverts a host to its previously known-good generation profile.
    async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;

    /// Observes `host`'s health without deploying anything (ADR-029).
    async fn observe_health(&self, host: &HostEntity) -> Result<HealthVerdict, NodError> {
        let _ = host;
        Err(NodError::internal(
            "health observation is not supported for this deployer",
        ))
    }

    /// Triggers a system reboot on the target host (ADR-017).
    async fn reboot(&self, host: &HostEntity) -> Result<(), NodError> {
        let _ = host;
        Err(NodError::internal("reboot not supported for this deployer"))
    }

    /// Returns the durable activation record status when the deployer keeps
    /// one (used by `exec.status` kind `activation` for restart-safe
    /// reconciliation).
    async fn activation_status(&self) -> Result<Option<serde_json::Value>, NodError> {
        Ok(None)
    }
}
