//! Persistence port for the shared GitOps rollout state document.

use async_trait::async_trait;

use crate::errors::NodError;
use crate::rollout::GitOpsRolloutState;

/// Loads and atomically stores `<state-dir>/shared/gitops-rollout.json`.
#[async_trait]
pub trait GitOpsRolloutStatePort: Send + Sync {
    /// Loads the persisted state, or `None` when no rollout has been saved.
    async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError>;

    /// Atomically stores `state` with shared-state permissions.
    async fn save(&self, state: &GitOpsRolloutState) -> Result<(), NodError>;

    /// Removes the persisted rollout state (reset path).
    async fn reset(&self) -> Result<(), NodError>;
}
