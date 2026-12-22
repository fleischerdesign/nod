//! Reconciler lock port.

use std::path::Path;

use crate::domain::errors::NodError;

/// Opaque held lock guard; dropping it releases the lock.
pub type LockGuard = Box<dyn Send + Sync>;

/// Acquires the single-reconciler lock for a state directory.
pub trait SyncLockPort: Send + Sync {
    /// Whether a live reconciler currently holds the lock.
    fn is_held(&self, state_dir: &Path) -> bool;

    /// Acquires the lock for `state_dir`.
    fn acquire(&self, state_dir: &Path) -> Result<LockGuard, NodError>;
}
