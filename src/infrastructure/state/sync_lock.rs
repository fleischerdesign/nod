//! File-backed reconciler lock adapter.

use std::path::Path;

use crate::domain::errors::NodError;
use crate::domain::ports::sync_lock::{LockGuard, SyncLockPort};
use crate::infrastructure::state::SyncLock;

/// Acquires the existing file lock used by the reconciler.
#[derive(Debug, Default)]
pub struct FileSyncLock;

impl FileSyncLock {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

impl SyncLockPort for FileSyncLock {
    fn is_held(&self, state_dir: &Path) -> bool {
        SyncLock::held(state_dir)
    }

    fn acquire(&self, state_dir: &Path) -> Result<LockGuard, NodError> {
        Ok(Box::new(SyncLock::acquire(state_dir)?))
    }
}
