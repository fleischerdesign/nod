//! Persistence port for desired-state authority, epoch and lease state.

use crate::authority::AuthorityState;
use crate::errors::NodError;

/// Loads and atomically stores the node's authority/lease state.
pub trait AuthorityStateStorePort: Send + Sync {
    /// Loads the state, defaulting to empty when absent.
    fn load(&self) -> Result<AuthorityState, NodError>;

    /// Atomically stores the state with private permissions.
    fn save(&self, state: &AuthorityState) -> Result<(), NodError>;
}
