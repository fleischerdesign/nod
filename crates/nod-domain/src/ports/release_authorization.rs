//! Persistence ports for customer-held authorization state and the
//! coordinator-side authorization directory (ADR-091).

use async_trait::async_trait;

use crate::errors::NodError;
use crate::release_authorization::ReleaseAuthorizationState;

/// Loads and atomically stores
/// `<state-dir>/private/release-authorizations.json` (schema 1, mode 0600).
#[async_trait]
pub trait ReleaseAuthorizationStatePort: Send + Sync {
    /// Loads the private authorization state, or `None` when absent.
    async fn load(&self) -> Result<Option<ReleaseAuthorizationState>, NodError>;

    /// Atomically stores the state with private permissions and a `.bak`
    /// copy of the previous valid document.
    async fn save(&self, state: &ReleaseAuthorizationState) -> Result<(), NodError>;
}

/// Loads candidate authorization documents from the coordinator's configured
/// `[gitops] release_authorizations_dir` (bounded to 256 files, 1 MiB each).
#[async_trait]
pub trait ReleaseAuthorizationDirectoryPort: Send + Sync {
    /// Returns `(file_name, raw_document_bytes)` in deterministic sorted order.
    async fn load_documents(&self) -> Result<Vec<(String, Vec<u8>)>, NodError>;
}
