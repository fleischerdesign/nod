//! Reconciler lock port.

use std::path::Path;

use crate::errors::NodError;

/// Opaque held lock guard; dropping it releases the lock.
pub type LockGuard = Box<dyn Send + Sync>;

/// Acquires the single-reconciler lock for a state directory.
pub trait SyncLockPort: Send + Sync {
    /// Whether a live reconciler currently holds the lock.
    fn is_held(&self, state_dir: &Path) -> bool;

    /// Acquires the lock for `state_dir`.
    fn acquire(&self, state_dir: &Path) -> Result<LockGuard, NodError>;
}

/// Acquires the single-runtime-instance lock for a state directory.
///
/// Any `nod daemon` holds this lock regardless of which workers are enabled.
/// It is separate from the GitOps lock so a runtime-only daemon does not block
/// `nod sync --once`.
pub trait RuntimeLockPort: Send + Sync {
    /// Whether a live daemon runtime currently holds the lock.
    fn is_held(&self, state_dir: &Path) -> bool;

    /// Acquires the runtime lock for `state_dir`.
    fn acquire(&self, state_dir: &Path) -> Result<LockGuard, NodError>;
}
