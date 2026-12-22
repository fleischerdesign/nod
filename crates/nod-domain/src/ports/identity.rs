//! Identity, trust-state and operation-journal persistence ports.

use async_trait::async_trait;

use crate::errors::NodError;
use crate::idempotency::OperationJournal;
use crate::identity::{IdentityState, NodeKeypair};

/// Loads, generates and atomically stores the node Ed25519 keypair.
///
/// Implementations must enforce private file permissions (0600), never log
/// secret bytes and write atomically.
pub trait NodeKeyStorePort: Send + Sync {
    /// Loads the existing keypair, or generates and stores a new one.
    fn load_or_generate(&self) -> Result<NodeKeypair, NodError>;

    /// Loads the existing keypair, if any.
    fn load(&self) -> Result<Option<NodeKeypair>, NodError>;

    /// Atomically stores the keypair with private permissions.
    fn store_atomic(&self, keypair: &NodeKeypair) -> Result<(), NodError>;
}

/// Loads and atomically stores the node's identity state (enrollment, trust,
/// rotation and revocation state).
pub trait IdentityStateStorePort: Send + Sync {
    /// Loads the state, defaulting to empty when absent.
    fn load(&self) -> Result<IdentityState, NodError>;

    /// Atomically stores the state with private permissions.
    fn save(&self, state: &IdentityState) -> Result<(), NodError>;
}

/// Loads and atomically stores the bounded operation journal.
pub trait OperationJournalPort: Send + Sync {
    /// Loads the journal, defaulting to a fresh bounded journal when absent.
    fn load(&self) -> Result<OperationJournal, NodError>;

    /// Atomically stores the journal with private permissions.
    fn save(&self, journal: &OperationJournal) -> Result<(), NodError>;
}

/// Marker to keep async_trait available for future async identity adapters.
#[async_trait]
pub trait IdentityPortsMarker: Send + Sync {}
