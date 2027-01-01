//! Persistence port for target-private boot assessment state (ADR-099).

use async_trait::async_trait;

use crate::boot_assessment::BootAssessmentState;
use crate::errors::NodError;

/// Loads and atomically stores
/// `<state-dir>/private/boot-assessment.json` (schema 1, mode 0600) with a
/// `.bak` copy of the previous valid document.
#[async_trait]
pub trait BootAssessmentStatePort: Send + Sync {
    /// Loads the private boot assessment state, or `None` when absent.
    async fn load(&self) -> Result<Option<BootAssessmentState>, NodError>;

    /// Atomically stores the state with private permissions and a backup.
    async fn save(&self, state: &BootAssessmentState) -> Result<(), NodError>;
}
