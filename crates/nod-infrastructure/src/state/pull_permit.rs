//! Private target pull-permit state store (`<state>/private/pull-permits.json`).

use async_trait::async_trait;
use std::fs;
use std::path::{Path, PathBuf};

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, private_dir, write_atomic_private,
};
use nod_domain::errors::NodError;
use nod_domain::permit::{PullPermitState, PULL_PERMIT_STATE_SCHEMA_VERSION};
use nod_domain::ports::pull_permit::PullPermitStatePort;

/// Name of the private permit state document.
pub const PULL_PERMIT_STATE_FILE: &str = "pull-permits.json";

/// Atomic private store for [`PullPermitState`].
#[derive(Debug, Clone)]
pub struct PrivatePullPermitStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl PrivatePullPermitStore {
    /// Creates the store inside `<dir>/private/pull-permits.json`.
    pub fn new(dir: &Path) -> Self {
        Self {
            base_dir: Some(dir.to_path_buf()),
            path: private_dir(dir).join(PULL_PERMIT_STATE_FILE),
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
impl PullPermitStatePort for PrivatePullPermitStore {
    async fn load(&self) -> Result<Option<PullPermitState>, NodError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    format!(
                        "cannot read pull permit state {}: {error}",
                        self.path.display()
                    ),
                ))
            }
        };
        let state = serde_json::from_slice::<PullPermitState>(&bytes).map_err(|error| {
            NodError::gitops(
                "gitops.pull_state_invalid",
                format!("invalid pull permit state {}: {error}", self.path.display()),
            )
        })?;
        state.validate()?;
        Ok(Some(state))
    }

    async fn save(&self, state: &PullPermitState) -> Result<(), NodError> {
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
        state.schema_version = PULL_PERMIT_STATE_SCHEMA_VERSION;
        state.pending.sort_by_key(|permit| permit.sequence);
        state.validate()?;
        let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
            NodError::internal(format!("cannot serialize pull permit state: {error}"))
        })?;
        write_atomic_private(&self.path, &serialized).map_err(|error| {
            NodError::internal(format!(
                "cannot write pull permit state {}: {error}",
                self.path.display()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::permit::PULL_PERMIT_STATE_SCHEMA_VERSION;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[tokio::test]
    async fn private_permit_state_round_trips_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivatePullPermitStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());
        let mut state = PullPermitState::new("target-a");
        state.last_sequence = 0;
        store.save(&state).await.unwrap();
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded.schema_version, PULL_PERMIT_STATE_SCHEMA_VERSION);
        assert_eq!(loaded.target_host.as_deref(), Some("target-a"));
        let meta = std::fs::metadata(store.path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let private_meta = std::fs::metadata(dir.path().join("private")).unwrap();
        assert_eq!(private_meta.permissions().mode() & 0o777, 0o700);
        assert_eq!(meta.gid(), private_meta.gid());
    }

    #[tokio::test]
    async fn old_schema_pull_permit_state_is_rejected_typed() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivatePullPermitStore::new(dir.path());
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let mut value = serde_json::to_value(PullPermitState::new("target-a")).unwrap();
        value["schema_version"] = serde_json::json!(1);
        std::fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.pull_state_invalid"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn corrupt_private_state_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivatePullPermitStore::new(dir.path());
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(store.path(), b"{ broken").unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.pull_state_invalid")
        );
    }
}
