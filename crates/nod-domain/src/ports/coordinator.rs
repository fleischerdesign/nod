//! Coordinator snapshot persistence port used by status operations.

use crate::coordinator::CoordinatorSnapshot;
use crate::errors::NodError;

/// Loads and saves coordinator status snapshots.
pub trait CoordinatorSnapshotStorePort: Send + Sync + std::fmt::Debug {
    /// Loads the latest snapshot, or `None` when no coordinator state exists.
    fn load(&self) -> Result<Option<CoordinatorSnapshot>, NodError>;

    /// Atomically stores a snapshot.
    fn save(&self, snapshot: &CoordinatorSnapshot) -> Result<(), NodError>;
}
