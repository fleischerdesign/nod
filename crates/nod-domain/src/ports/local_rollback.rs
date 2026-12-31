//! Persistence port for target-private local rollback state (ADR-098).

use async_trait::async_trait;

use crate::errors::NodError;
use crate::local_rollback::LocalRollbackState;

/// Loads and atomically stores
/// `<state-dir>/private/pull-local-rollback.json` (schema 1, mode 0600).
#[async_trait]
pub trait LocalRollbackStatePort: Send + Sync {
    /// Loads the private rollback state, or `None` when absent.
    async fn load(&self) -> Result<Option<LocalRollbackState>, NodError>;

    /// Atomically stores the state with private permissions.
    async fn save(&self, state: &LocalRollbackState) -> Result<(), NodError>;
}
