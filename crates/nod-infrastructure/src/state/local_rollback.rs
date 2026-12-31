//! Private target local-rollback state store
//! (`<state>/private/pull-local-rollback.json`, ADR-098).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use uuid::Uuid;

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, private_dir, PRIVATE_FILE_MODE,
};
use nod_domain::errors::NodError;
use nod_domain::local_rollback::{
    LocalRollbackState, LOCAL_ROLLBACK_STATE_INVALID_CODE, LOCAL_ROLLBACK_STATE_SCHEMA_VERSION,
};
use nod_domain::ports::local_rollback::LocalRollbackStatePort;

/// Name of the private local rollback state document.
pub const LOCAL_ROLLBACK_STATE_FILE: &str = "pull-local-rollback.json";

/// Atomic private store for [`LocalRollbackState`].
#[derive(Debug, Clone)]
pub struct PrivateLocalRollbackStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl PrivateLocalRollbackStore {
    /// Creates the store inside `<dir>/private/pull-local-rollback.json`.
    pub fn new(dir: &Path) -> Self {
        Self {
            base_dir: Some(dir.to_path_buf()),
            path: private_dir(dir).join(LOCAL_ROLLBACK_STATE_FILE),
        }
    }

    /// Creates the store at an explicit document path.
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            base_dir: None,
            path,
        }
    }

    /// The document path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[async_trait]
impl LocalRollbackStatePort for PrivateLocalRollbackStore {
    async fn load(&self) -> Result<Option<LocalRollbackState>, NodError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::gitops(
                    LOCAL_ROLLBACK_STATE_INVALID_CODE,
                    format!(
                        "cannot read local rollback state {}: {error}",
                        self.path.display()
                    ),
                ))
            }
        };
        let state = serde_json::from_slice::<LocalRollbackState>(&bytes).map_err(|error| {
            NodError::gitops(
                LOCAL_ROLLBACK_STATE_INVALID_CODE,
                format!(
                    "invalid local rollback state {}: {error}",
                    self.path.display()
                ),
            )
        })?;
        state.validate()?;
        Ok(Some(state))
    }

    async fn save(&self, state: &LocalRollbackState) -> Result<(), NodError> {
        if let Some(base) = &self.base_dir {
            ensure_state_layout(base).map_err(|error| {
                NodError::internal(format!(
                    "cannot prepare state directory {}: {error}",
                    base.display()
                ))
            })?;
        }
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            ensure_private_dir(parent).map_err(|error| {
                NodError::internal(format!(
                    "cannot prepare private directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let mut state = state.clone();
        state.schema_version = LOCAL_ROLLBACK_STATE_SCHEMA_VERSION;
        state.validate()?;
        let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
            NodError::internal(format!("cannot serialize local rollback state: {error}"))
        })?;
        write_atomic_private_fsynced(&self.path, &serialized).map_err(|error| {
            NodError::internal(format!(
                "cannot write local rollback state {}: {error}",
                self.path.display()
            ))
        })
    }
}

/// Writes `bytes` to a unique temp file, fsyncs the file, renames over the
/// target and fsyncs the parent directory (ADR-098).
fn write_atomic_private_fsynced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("local-rollback");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        let dir = File::open(parent)?;
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::local_rollback::{LocalRollbackOutcome, LocalRollbackStatus};
    use nod_domain::time::from_unix_secs;

    #[tokio::test]
    async fn private_rollback_state_round_trips_with_owner_only_permissions_and_fsync_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateLocalRollbackStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());

        let mut state = LocalRollbackState::new();
        state.quarantine_closure("/nix/store/bad");
        state.push_outcome(LocalRollbackOutcome {
            permit_id: "p-1".into(),
            status: LocalRollbackStatus::Succeeded,
            previous_closure: Some("/nix/store/old".into()),
            reason_code: None,
            detail: None,
            finished_at: from_unix_secs(10),
        });
        store.save(&state).await.unwrap();
        let metadata = std::fs::metadata(store.path()).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(store.load().await.unwrap().unwrap(), state);

        // Re-saving replaces atomically and leaves no temp files behind.
        store.save(&state).await.unwrap();
        let entries: Vec<_> = std::fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "unexpected temp files: {entries:?}");
    }

    #[tokio::test]
    async fn corrupt_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateLocalRollbackStore::new(dir.path());
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(store.path(), b"{\"schema_version\":99}").unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(&error, NodError::GitOps { code, .. } if code == LOCAL_ROLLBACK_STATE_INVALID_CODE),
            "unexpected error: {error:?}"
        );
    }
}
