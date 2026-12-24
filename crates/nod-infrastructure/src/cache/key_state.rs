//! Atomic file-backed cache key lifecycle/revocation state.
//!
//! State contains only key ids, public keys, lifecycle flags and revocation
//! timestamps/reasons. No private key material is ever written here. Updates
//! use a synced temporary file, fsync, permissions (shared cache layout:
//! directory 2770, file 0660) and atomic rename so a live process observes a
//! complete prior or new state, never a partial file.

use std::path::{Path, PathBuf};

use nod_domain::cache::keys::{CacheKeyState, CACHE_KEY_STATE_VERSION};
use nod_domain::cache::model::CacheNamespace;
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheKeyStatePort;

const MAX_KEY_STATE_BYTES: u64 = 1024 * 1024;

/// File-backed per-namespace key state store.
#[derive(Debug, Clone)]
pub struct FileCacheKeyStateStore {
    dir: PathBuf,
}

impl FileCacheKeyStateStore {
    /// Creates a store rooted at `<cache>/keys`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, namespace: &CacheNamespace) -> PathBuf {
        self.dir.join(format!("{}.json", namespace.as_str()))
    }

    fn prepare_dir(&self) -> Result<(), NodError> {
        crate::state::shared::ensure_shared_dir(&self.dir).map_err(|error| {
            NodError::config(format!(
                "cannot create cache key state directory {}: {error}",
                self.dir.display()
            ))
        })
    }
}

impl CacheKeyStatePort for FileCacheKeyStateStore {
    fn load(&self, namespace: &CacheNamespace) -> Result<Option<CacheKeyState>, NodError> {
        namespace.validate()?;
        let path = self.path(namespace);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::artifact(
                    "cache.keys.state",
                    format!("cannot read cache key state {}: {error}", path.display()),
                ))
            }
        };
        if !metadata.is_file() {
            return Err(NodError::artifact(
                "cache.keys.state",
                format!("cache key state {} is not a regular file", path.display()),
            ));
        }
        if metadata.len() > MAX_KEY_STATE_BYTES {
            return Err(NodError::artifact(
                "cache.keys.state",
                "cache key state exceeds size bound",
            ));
        }
        let raw = std::fs::read_to_string(&path).map_err(|error| {
            NodError::artifact(
                "cache.keys.state",
                format!("cannot read cache key state {}: {error}", path.display()),
            )
        })?;
        let state: CacheKeyState = serde_json::from_str(&raw).map_err(|error| {
            NodError::artifact(
                "cache.keys.state",
                format!("invalid cache key state {}: {error}", path.display()),
            )
        })?;
        if state.version != CACHE_KEY_STATE_VERSION {
            return Err(NodError::artifact(
                "cache.keys.state",
                format!(
                    "unsupported cache key state version {} (expected {})",
                    state.version, CACHE_KEY_STATE_VERSION
                ),
            ));
        }
        state.validate().map_err(NodError::from)?;
        Ok(Some(state))
    }

    fn save(&self, namespace: &CacheNamespace, state: &CacheKeyState) -> Result<(), NodError> {
        namespace.validate()?;
        state.validate()?;
        self.prepare_dir()?;
        let path = self.path(namespace);
        let bytes = serde_json::to_vec_pretty(state).map_err(|error| {
            NodError::internal(format!("cannot encode cache key state: {error}"))
        })?;
        if bytes.len() as u64 > MAX_KEY_STATE_BYTES {
            return Err(NodError::artifact(
                "cache.keys.state",
                "cache key state exceeds size bound",
            ));
        }
        let temp = self.dir.join(format!(
            ".{}.{}.tmp",
            namespace.as_str(),
            uuid::Uuid::new_v4()
        ));
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&temp).map_err(|error| {
                NodError::artifact(
                    "cache.keys.state",
                    format!("cannot create cache key state temp: {error}"),
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o660)).map_err(
                    |error| {
                        NodError::artifact(
                            "cache.keys.state",
                            format!("cannot set cache key state permissions: {error}"),
                        )
                    },
                )?;
            }
            file.write_all(&bytes).map_err(|error| {
                NodError::artifact(
                    "cache.keys.state",
                    format!("cannot write cache key state temp: {error}"),
                )
            })?;
            file.sync_all().map_err(|error| {
                NodError::artifact(
                    "cache.keys.state",
                    format!("cannot sync cache key state temp: {error}"),
                )
            })?;
        }
        std::fs::rename(&temp, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            NodError::artifact(
                "cache.keys.state",
                format!("cannot atomically replace cache key state: {error}"),
            )
        })?;
        if let Ok(dir) = std::fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// Builds a file state store for a cache directory.
pub fn key_state_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("keys")
}
