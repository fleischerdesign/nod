//! Provider declaration and state ports used by the provider operations.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::desired::{Desired, DesiredSource};
use crate::errors::NodError;
use crate::ownership::Ownership;
use crate::policy::Policy;
use crate::ports::sync_lock::LockGuard;
use crate::provider::{
    ApplyResponse, Change, DesiredResource, Handshake, ObserveResponse, ObservedResource,
    PlanResponse, ProviderOrder, RollbackPlan,
};

/// One provider resolved from the fleet declaration.
#[derive(Debug, Clone)]
pub struct ProviderDeclaration {
    /// Provider name.
    pub name: String,
    /// Provider executable.
    pub command: PathBuf,
    /// Settings passed to the provider (empty object by default).
    pub settings: serde_json::Value,
    /// Declared desired state, when any.
    pub desired: Option<DesiredSource>,
    /// Whether the daemon may apply changes.
    pub apply: bool,
    /// Daemon cadence in seconds.
    pub interval_secs: u64,
    /// Per-operation timeout in seconds.
    pub timeout_secs: u64,
    /// Ordering relative to host sweeps.
    pub order: ProviderOrder,
    /// Environment variable names forwarded to the provider.
    pub env: Vec<String>,
    /// Deletion policy declared for this provider.
    pub policy: Policy,
}

impl ProviderDeclaration {
    /// Settings with the empty-object default applied.
    pub fn settings_or_empty(&self) -> serde_json::Value {
        if self.settings.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            self.settings.clone()
        }
    }
}

/// Loads provider declarations from the flake output or `.nod.toml`.
#[async_trait]
pub trait ProviderDeclarationPort: Send + Sync {
    /// Loads all declared providers in deterministic name order.
    async fn declarations(
        &self,
        flake_path: &Path,
        config: Option<&Path>,
    ) -> Result<Vec<ProviderDeclaration>, NodError>;

    /// Resolves an inline or file-backed desired-state source.
    fn resolve_desired(&self, source: &DesiredSource) -> Result<Desired, NodError>;
}

/// Persists provider ownership records, rollback plans and locks.
pub trait ProviderStatePort: Send + Sync {
    /// Loads the ownership record for `provider`, defaulting when absent.
    fn load_ownership(&self, state_dir: &Path, provider: &str) -> Result<Ownership, NodError>;

    /// Saves the ownership record.
    fn save_ownership(&self, state_dir: &Path, record: &Ownership) -> Result<(), NodError>;

    /// Saves the rollback plan for a provider.
    fn save_plan(&self, state_dir: &Path, plan: &RollbackPlan) -> Result<(), NodError>;

    /// Loads the recorded rollback plan, when present.
    fn load_plan(&self, state_dir: &Path, provider: &str)
        -> Result<Option<RollbackPlan>, NodError>;

    /// Removes the recorded rollback plan.
    fn clear_plan(&self, state_dir: &Path, provider: &str) -> Result<(), NodError>;

    /// Acquires the per-provider reconciliation lock.
    fn acquire_lock(&self, state_dir: &Path, provider: &str) -> Result<LockGuard, NodError>;
}

/// One open provider protocol session.
///
/// The provider runtime adapter starts the provider process, performs the
/// handshake and exposes the provider conversation through this port.
#[async_trait]
pub trait ProviderSessionPort: Send {
    /// Handshake returned by the provider when the session opened.
    fn handshake(&self) -> &Handshake;

    /// Observes the provider's world.
    async fn observe(&mut self, settings: &serde_json::Value) -> Result<ObserveResponse, NodError>;

    /// Asks the provider for a plan.
    async fn plan(
        &mut self,
        settings: &serde_json::Value,
        desired: &[DesiredResource],
        observed: &[ObservedResource],
    ) -> Result<PlanResponse, NodError>;

    /// Applies exactly the approved changes.
    async fn apply(
        &mut self,
        settings: &serde_json::Value,
        changes: &[Change],
    ) -> Result<ApplyResponse, NodError>;

    /// Invokes any optional operation advertised in the handshake.
    ///
    /// `arguments` is a JSON object merged into the request frame alongside
    /// `op` and `config`; the provider decides the operation's argument shape.
    async fn invoke_operation(
        &mut self,
        operation: &str,
        settings: &serde_json::Value,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, NodError>;
}

/// Opens provider sessions for reconcile/adopt/rollback use cases.
#[async_trait]
pub trait ProviderFactoryPort: Send + Sync {
    /// Starts `command`, performs the handshake and returns the open session.
    async fn open(
        &self,
        command: &Path,
        timeout: std::time::Duration,
        env: &[String],
    ) -> Result<Box<dyn ProviderSessionPort>, NodError>;
}
