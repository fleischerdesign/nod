//! Provider declaration and state ports used by the provider operations.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::domain::desired::{Desired, DesiredSource};
use crate::domain::errors::NodError;
use crate::domain::ownership::Ownership;
use crate::domain::policy::Policy;
use crate::domain::ports::sync_lock::LockGuard;
use crate::domain::provider::{ProviderOrder, RollbackPlan};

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
