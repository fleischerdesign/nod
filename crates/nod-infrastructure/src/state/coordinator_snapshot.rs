//! File-backed coordinator status snapshot (`<state>/shared/coordinator-state.json`).

use std::fs;
use std::path::{Path, PathBuf};

use nod_domain::coordinator::CoordinatorSnapshot;
use nod_domain::errors::NodError;
use nod_domain::ports::coordinator::CoordinatorSnapshotStorePort;

use crate::state::shared::{ensure_state_layout, shared_dir, write_atomic_shared};

/// Shared coordinator snapshot store with atomic replace.
#[derive(Debug, Clone)]
pub struct FileCoordinatorSnapshotStore {
    base: PathBuf,
    path: PathBuf,
}

impl FileCoordinatorSnapshotStore {
    /// Builds a store rooted at `<state_dir>/shared/coordinator-state.json`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let base = state_dir.as_ref().to_path_buf();
        let path = shared_dir(&base).join("coordinator-state.json");
        Self { base, path }
    }

    /// Path of the persisted snapshot.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl CoordinatorSnapshotStorePort for FileCoordinatorSnapshotStore {
    fn load(&self) -> Result<Option<CoordinatorSnapshot>, NodError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read coordinator snapshot {}: {error}",
                    self.path.display()
                )))
            }
        };
        serde_json::from_str(&raw).map(Some).map_err(|error| {
            NodError::config(format!(
                "invalid coordinator snapshot {}: {error}",
                self.path.display()
            ))
        })
    }

    fn save(&self, snapshot: &CoordinatorSnapshot) -> Result<(), NodError> {
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state layout {}: {error}",
                self.base.display()
            ))
        })?;
        let raw = serde_json::to_vec_pretty(snapshot).map_err(|error| {
            NodError::config(format!("cannot serialize coordinator snapshot: {error}"))
        })?;
        write_atomic_shared(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write coordinator snapshot {}: {error}",
                self.path.display()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::coordinator::COORDINATOR_SNAPSHOT_VERSION;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::time::from_unix_secs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn snapshot_round_trips_with_shared_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCoordinatorSnapshotStore::new(dir.path());
        assert!(store.load().unwrap().is_none());
        let snapshot = CoordinatorSnapshot::empty(
            NodeKeypair::from_secret_bytes([5; 32]).node_id(),
            Some("acme".into()),
            Some("default".into()),
            from_unix_secs(1_700_000_000),
        );
        assert_eq!(snapshot.schema_version, COORDINATOR_SNAPSHOT_VERSION);
        store.save(&snapshot).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        assert_eq!(store.load().unwrap(), Some(snapshot));
    }
}
