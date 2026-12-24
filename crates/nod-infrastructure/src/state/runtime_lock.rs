//! File-backed runtime-instance lock adapter.

use std::path::Path;

use crate::state::RuntimeLock;
use nod_domain::errors::NodError;
use nod_domain::ports::sync_lock::{LockGuard, RuntimeLockPort};

/// Acquires the runtime-instance lock held by every daemon runtime.
#[derive(Debug, Default)]
pub struct FileRuntimeLock;

impl FileRuntimeLock {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

impl RuntimeLockPort for FileRuntimeLock {
    fn is_held(&self, state_dir: &Path) -> bool {
        RuntimeLock::held(state_dir)
    }

    fn acquire(&self, state_dir: &Path) -> Result<LockGuard, NodError> {
        Ok(Box::new(RuntimeLock::acquire(state_dir)?))
    }
}
