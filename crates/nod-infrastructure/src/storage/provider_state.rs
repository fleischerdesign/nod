//! File-backed provider state adapter (ownership, rollback plans, locks).

use std::path::Path;

use crate::state::provider_lock::ProviderLock;
use crate::storage::provider_ownership::ProviderOwnershipStore;
use crate::storage::provider_plan::ProviderPlanStore;
use nod_domain::errors::NodError;
use nod_domain::ownership::Ownership;
use nod_domain::ports::provider_runtime::ProviderStatePort;
use nod_domain::ports::sync_lock::LockGuard;
use nod_domain::provider::RollbackPlan;

/// Stores provider state under `<state_dir>/providers/`.
#[derive(Debug, Default)]
pub struct FileProviderState;

impl FileProviderState {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

impl ProviderStatePort for FileProviderState {
    fn load_ownership(&self, state_dir: &Path, provider: &str) -> Result<Ownership, NodError> {
        Ok(ProviderOwnershipStore::new(state_dir)
            .load(provider)?
            .unwrap_or_default())
    }

    fn save_ownership(&self, state_dir: &Path, record: &Ownership) -> Result<(), NodError> {
        ProviderOwnershipStore::new(state_dir).save(record)
    }

    fn save_plan(&self, state_dir: &Path, plan: &RollbackPlan) -> Result<(), NodError> {
        ProviderPlanStore::new(state_dir).save(plan)
    }

    fn load_plan(
        &self,
        state_dir: &Path,
        provider: &str,
    ) -> Result<Option<RollbackPlan>, NodError> {
        ProviderPlanStore::new(state_dir).load(provider)
    }

    fn clear_plan(&self, state_dir: &Path, provider: &str) -> Result<(), NodError> {
        ProviderPlanStore::new(state_dir).clear(provider)
    }

    fn acquire_lock(&self, state_dir: &Path, provider: &str) -> Result<LockGuard, NodError> {
        Ok(Box::new(ProviderLock::acquire(state_dir, provider)?))
    }
}
