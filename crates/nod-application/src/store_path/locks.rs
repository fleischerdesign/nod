//! Lock acquisition helpers for same-root pulls and per-path imports.

use std::time::Duration;

use nod_domain::ports::store_path::{StorePathLockGuard, StorePathLockPort};
use nod_domain::store_path::{path_hash_key, StorePathError, StorePathLockKind};

/// Acquires the cross-process root lock for `root`.
pub async fn lock_root(
    locks: &dyn StorePathLockPort,
    root: &str,
    timeout: Duration,
) -> Result<Box<dyn StorePathLockGuard>, StorePathError> {
    let key = path_hash_key(root)?;
    locks.lock(StorePathLockKind::Root, &key, timeout).await
}

/// Acquires the per-path import lock for `path` (never nest path locks).
pub async fn lock_path(
    locks: &dyn StorePathLockPort,
    path: &str,
    timeout: Duration,
) -> Result<Box<dyn StorePathLockGuard>, StorePathError> {
    let key = path_hash_key(path)?;
    locks.lock(StorePathLockKind::Path, &key, timeout).await
}

/// Default bounded lock timeout derived from transfer request timeout.
pub fn default_lock_timeout(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs.max(1))
}
