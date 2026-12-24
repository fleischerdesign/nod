//! Persistence port for target-private pull permit state.

use async_trait::async_trait;

use crate::errors::NodError;
use crate::permit::PullPermitState;

/// Loads and atomically stores `<state-dir>/private/pull-permits.json`.
#[async_trait]
pub trait PullPermitStatePort: Send + Sync {
    /// Loads the private target permit state, or `None` when absent.
    async fn load(&self) -> Result<Option<PullPermitState>, NodError>;

    /// Atomically stores the state with private permissions.
    async fn save(&self, state: &PullPermitState) -> Result<(), NodError>;
}
