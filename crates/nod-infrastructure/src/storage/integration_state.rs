//! File-backed integration state adapter (ownership, rollback plans, locks).

use std::path::Path;

use crate::state::integration_lock::IntegrationLock;
use crate::storage::integration_ownership::IntegrationOwnershipStore;
use crate::storage::integration_plan::IntegrationPlanStore;
use crate::storage::integration_revisions::IntegrationRevisionStore;
use nod_domain::errors::NodError;
use nod_domain::integration_revision::IntegrationRevisionHistory;
use nod_domain::ownership::Ownership;
use nod_domain::ports::integration_runtime::IntegrationStatePort;
use nod_domain::ports::sync_lock::LockGuard;
use nod_domain::provider::RollbackPlan;

/// Stores integration state under `<state_dir>/shared/integrations/`.
#[derive(Debug, Default)]
pub struct FileIntegrationState;

impl FileIntegrationState {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

impl IntegrationStatePort for FileIntegrationState {
    fn load_ownership(&self, state_dir: &Path, integration: &str) -> Result<Ownership, NodError> {
        Ok(IntegrationOwnershipStore::new(state_dir)
            .load(integration)?
            .unwrap_or_default())
    }

    fn save_ownership(&self, state_dir: &Path, record: &Ownership) -> Result<(), NodError> {
        IntegrationOwnershipStore::new(state_dir).save(record)
    }

    fn save_plan(&self, state_dir: &Path, plan: &RollbackPlan) -> Result<(), NodError> {
        IntegrationPlanStore::new(state_dir).save(plan)
    }

    fn load_plan(
        &self,
        state_dir: &Path,
        integration: &str,
    ) -> Result<Option<RollbackPlan>, NodError> {
        IntegrationPlanStore::new(state_dir).load(integration)
    }

    fn clear_plan(&self, state_dir: &Path, integration: &str) -> Result<(), NodError> {
        IntegrationPlanStore::new(state_dir).clear(integration)
    }

    fn load_revisions(
        &self,
        state_dir: &Path,
        integration: &str,
    ) -> Result<Option<IntegrationRevisionHistory>, NodError> {
        IntegrationRevisionStore::new(state_dir).load(integration)
    }

    fn save_revisions(
        &self,
        state_dir: &Path,
        history: &IntegrationRevisionHistory,
    ) -> Result<(), NodError> {
        IntegrationRevisionStore::new(state_dir).save(history)
    }

    fn acquire_lock(&self, state_dir: &Path, integration: &str) -> Result<LockGuard, NodError> {
        Ok(Box::new(IntegrationLock::acquire(state_dir, integration)?))
    }
}
