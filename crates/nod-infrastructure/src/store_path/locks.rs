//! Cross-process `flock` + in-process path/root locks for store-path
//! single-flight imports and publications.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use nod_domain::ports::store_path::{StorePathLockGuard, StorePathLockPort};
use nod_domain::store_path::{StorePathError, StorePathLockKind};

use crate::state::shared::ensure_shared_dir;

struct FileLockGuard {
    _file: File,
}

impl StorePathLockGuard for FileLockGuard {}

/// File-backed lock adapter. Locks are non-blocking `flock` calls retried
/// until the bounded timeout; the kernel releases them automatically if the
/// process crashes.
#[derive(Debug, Clone)]
pub struct FileStorePathLocks {
    dir: PathBuf,
}

impl FileStorePathLocks {
    /// Creates a lock adapter rooted at `dir` (created on demand).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Lock directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn lock_file_name(kind: StorePathLockKind, key: &str) -> Result<String, StorePathError> {
        if key.is_empty()
            || key.len() > 128
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            || key == "."
            || key == ".."
        {
            return Err(StorePathError::Invalid(
                "lock key must be a bounded token without path separators".into(),
            ));
        }
        let prefix = match kind {
            StorePathLockKind::Root => "root",
            StorePathLockKind::Path => "path",
        };
        Ok(format!("{prefix}-{key}.lock"))
    }
}

#[async_trait]
impl StorePathLockPort for FileStorePathLocks {
    async fn lock(
        &self,
        kind: StorePathLockKind,
        key: &str,
        timeout: Duration,
    ) -> Result<Box<dyn StorePathLockGuard>, StorePathError> {
        let file_name = Self::lock_file_name(kind, key)?;
        ensure_shared_dir(&self.dir).map_err(|error| {
            StorePathError::Io(format!(
                "cannot create lock directory {}: {error}",
                self.dir.display()
            ))
        })?;
        let path = self.dir.join(&file_name);
        let deadline = Instant::now() + timeout;
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o660)
                .open(&path)
                .map_err(|error| {
                    StorePathError::Io(format!(
                        "cannot open store-path lock {}: {error}",
                        path.display()
                    ))
                })?;
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Box::new(FileLockGuard { _file: file }));
            }
            let error = std::io::Error::last_os_error();
            let would_block = error.raw_os_error() == Some(libc::EAGAIN);
            if !would_block {
                return Err(StorePathError::Io(format!(
                    "cannot lock store-path lock {}: {error}",
                    path.display()
                )));
            }
            if Instant::now() >= deadline {
                return Err(StorePathError::Busy(format!(
                    "timed out waiting for store-path lock {file_name}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::store_path::path_hash_key;

    #[tokio::test]
    async fn flock_locks_are_exclusive_and_release_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let locks = FileStorePathLocks::new(temp.path().join("locks"));
        let key = path_hash_key("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root").unwrap();
        let first = locks
            .lock(StorePathLockKind::Root, &key, Duration::from_millis(50))
            .await
            .unwrap();
        let second = locks
            .lock(StorePathLockKind::Root, &key, Duration::from_millis(30))
            .await;
        assert!(matches!(second, Err(StorePathError::Busy(_))));
        // A different lock key is independent.
        let other = locks
            .lock(
                StorePathLockKind::Path,
                &path_hash_key("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-other").unwrap(),
                Duration::from_millis(50),
            )
            .await
            .unwrap();
        drop(first);
        drop(other);
        let again = locks
            .lock(StorePathLockKind::Root, &key, Duration::from_millis(50))
            .await
            .unwrap();
        drop(again);
    }

    #[tokio::test]
    async fn lock_keys_reject_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let locks = FileStorePathLocks::new(temp.path());
        assert!(locks
            .lock(
                StorePathLockKind::Path,
                "../escape",
                Duration::from_millis(10)
            )
            .await
            .is_err());
    }
}
