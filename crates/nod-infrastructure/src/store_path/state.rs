//! Persistent state adapter for core store-path distribution: atomic
//! `published.json` root registry under `<state>/shared/store`.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::Mutex;

use nod_domain::ports::store_path::StorePathStatePort;
use nod_domain::store_path::{PublishedRoot, StorePathError};

use crate::state::shared::{ensure_shared_dir, write_atomic_shared};

struct StateFlock {
    file: File,
}

impl Drop for StateFlock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Filesystem-backed published-root registry with cross-process flock around
/// every load/merge/save mutation.
#[derive(Debug)]
pub struct FileStorePathState {
    root: PathBuf,
    path: PathBuf,
    flock_path: PathBuf,
    lock: Mutex<()>,
}

impl FileStorePathState {
    /// Opens the state directory (created on demand with shared permissions).
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, StorePathError> {
        let root = root.into();
        ensure_shared_dir(&root).map_err(|error| {
            StorePathError::Io(format!(
                "cannot create store-path state directory {}: {error}",
                root.display()
            ))
        })?;
        let path = root.join("published.json");
        let flock_path = root.join("locks").join("published.lock");
        Ok(Self {
            root,
            path,
            flock_path,
            lock: Mutex::new(()),
        })
    }

    /// State root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Published root registry file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn acquire_flock(&self) -> Result<StateFlock, StorePathError> {
        let parent = self
            .flock_path
            .parent()
            .ok_or_else(|| StorePathError::Io("published lock path has no parent".into()))?;
        ensure_shared_dir(parent).map_err(|error| {
            StorePathError::Io(format!(
                "cannot create state lock directory {}: {error}",
                parent.display()
            ))
        })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o660)
            .open(&self.flock_path)
            .map_err(|error| {
                StorePathError::Io(format!(
                    "cannot open published state lock {}: {error}",
                    self.flock_path.display()
                ))
            })?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 {
                return Ok(StateFlock { file });
            }
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(StorePathError::Io(format!(
                "cannot lock published state {}: {error}",
                self.flock_path.display()
            )));
        }
    }

    fn load_sync(&self) -> Result<Vec<PublishedRoot>, StorePathError> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                if bytes.is_empty() {
                    return Ok(Vec::new());
                }
                let roots: Vec<PublishedRoot> =
                    serde_json::from_slice(&bytes).map_err(|error| {
                        StorePathError::Io(format!(
                            "corrupt published root registry {}: {error}",
                            self.path.display()
                        ))
                    })?;
                Ok(roots)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(StorePathError::Io(format!(
                "cannot read published root registry {}: {error}",
                self.path.display()
            ))),
        }
    }

    fn save_sync(&self, roots: &[PublishedRoot]) -> Result<(), StorePathError> {
        let mut sorted = roots.to_vec();
        sorted.sort_by(|left, right| left.root.cmp(&right.root));
        let bytes = serde_json::to_vec_pretty(&sorted).map_err(|error| {
            StorePathError::Io(format!("cannot encode published roots: {error}"))
        })?;
        ensure_shared_dir(&self.root).map_err(|error| {
            StorePathError::Io(format!("cannot create store-path state dir: {error}"))
        })?;
        write_atomic_shared(&self.path, &bytes).map_err(|error| {
            StorePathError::Io(format!(
                "cannot write published root registry {}: {error}",
                self.path.display()
            ))
        })
    }
}

#[async_trait]
impl StorePathStatePort for FileStorePathState {
    async fn load_published_roots(&self) -> Result<Vec<PublishedRoot>, StorePathError> {
        let _guard = self.lock.lock().await;
        let _flock = self.acquire_flock()?;
        self.load_sync()
    }

    async fn save_published_roots(&self, roots: &[PublishedRoot]) -> Result<(), StorePathError> {
        let _guard = self.lock.lock().await;
        let _flock = self.acquire_flock()?;
        self.save_sync(roots)
    }

    async fn put_published_root(&self, root: &PublishedRoot) -> Result<(), StorePathError> {
        root.validate()?;
        let _guard = self.lock.lock().await;
        let _flock = self.acquire_flock()?;
        let mut roots = self.load_sync()?;
        roots.retain(|existing| existing.root != root.root);
        roots.push(root.clone());
        self.save_sync(&roots)
    }

    async fn remove_published_root(&self, root: &str) -> Result<(), StorePathError> {
        let _guard = self.lock.lock().await;
        let _flock = self.acquire_flock()?;
        let mut roots = self.load_sync()?;
        let before = roots.len();
        roots.retain(|existing| existing.root != root);
        if roots.len() != before {
            self.save_sync(&roots)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::artifact::ArtifactHash;
    use nod_domain::time::from_unix_secs;

    fn root(path: &str) -> PublishedRoot {
        PublishedRoot {
            root: path.into(),
            closure_digest: ArtifactHash::of_bytes(b"digest"),
            path_count: 2,
            total_nar_bytes: 100,
            owner: "test".into(),
            expires_at: Some(from_unix_secs(1000)),
        }
    }

    #[tokio::test]
    async fn published_roots_roundtrip_atomically_and_remove() {
        let temp = tempfile::tempdir().unwrap();
        let state = FileStorePathState::new(temp.path().join("store")).unwrap();
        assert!(state.load_published_roots().await.unwrap().is_empty());
        let first = root("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-one");
        let second = root("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-two");
        state.put_published_root(&second).await.unwrap();
        state.put_published_root(&first).await.unwrap();
        let loaded = state.load_published_roots().await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].root, first.root);
        assert_eq!(loaded[1].root, second.root);
        state.remove_published_root(&first.root).await.unwrap();
        let loaded = state.load_published_roots().await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].root, second.root);
        // Shared permissions 0660 on the registry file.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o660);
        // Persistent state stores only public paths/digests/labels: no
        // credentials, private keys or endpoint tickets.
        let persisted = std::fs::read_to_string(state.path()).unwrap();
        for forbidden in ["private_key", "secret", "credential", "ticket"] {
            assert!(
                !persisted.to_ascii_lowercase().contains(forbidden),
                "published state contains `{forbidden}`"
            );
        }
    }
}
