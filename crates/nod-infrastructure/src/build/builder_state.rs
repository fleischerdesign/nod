//! Private owner-only builder lease/fencing/result state repository
//! (`<state>/private/build/state.json`, mode 0600).

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, private_dir, write_atomic_private,
};
use nod_domain::build::builder_state::{BuildBuilderState, BUILD_BUILDER_STATE_SCHEMA_VERSION};
use nod_domain::build::error::BuildError;
use nod_domain::errors::NodError;
use nod_domain::ports::build::BuildBuilderStatePort;

/// Directory name under private state for build worker state.
pub const BUILD_PRIVATE_DIR: &str = "build";
/// Private builder state document name.
pub const BUILD_BUILDER_STATE_FILE: &str = "state.json";

/// Atomic private builder state store.
#[derive(Debug, Clone)]
pub struct PrivateBuildBuilderStateStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl PrivateBuildBuilderStateStore {
    /// Creates the store inside `<state-dir>/private/build/state.json`.
    pub fn new(state_root: impl AsRef<Path>) -> Self {
        let root = state_root.as_ref();
        Self {
            base_dir: Some(root.to_path_buf()),
            path: private_dir(root)
                .join(BUILD_PRIVATE_DIR)
                .join(BUILD_BUILDER_STATE_FILE),
        }
    }

    /// Creates the store at an explicit document path.
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            base_dir: None,
            path,
        }
    }

    /// The state document path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[async_trait]
impl BuildBuilderStatePort for PrivateBuildBuilderStateStore {
    async fn load(&self) -> Result<Option<BuildBuilderState>, NodError> {
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::build(BuildError::StateInconsistent(format!(
                    "cannot read build builder state {}: {error}",
                    self.path.display()
                ))))
            }
        };
        let state: BuildBuilderState = serde_json::from_slice(&bytes).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "corrupt/unknown build builder state {}: {error}",
                self.path.display()
            )))
        })?;
        state.validate().map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "invalid build builder state {}: {error}",
                self.path.display()
            )))
        })?;
        Ok(Some(state))
    }

    async fn save(&self, state: &BuildBuilderState) -> Result<(), NodError> {
        if state.schema_version != BUILD_BUILDER_STATE_SCHEMA_VERSION {
            return Err(NodError::build(BuildError::StateInconsistent(
                "unsupported build builder state schema version".into(),
            )));
        }
        state.validate().map_err(NodError::from)?;
        if let Some(base) = &self.base_dir {
            ensure_state_layout(base).map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot prepare state layout {}: {error}",
                    base.display()
                )))
            })?;
        }
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            ensure_private_dir(parent).map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot prepare private build state directory {}: {error}",
                    parent.display()
                )))
            })?;
        }
        let serialized = serde_json::to_vec_pretty(state).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "cannot serialize build builder state: {error}"
            )))
        })?;
        write_atomic_private(&self.path, &serialized).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "cannot write build builder state {}: {error}",
                self.path.display()
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::identity::NodeKeypair;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[tokio::test]
    async fn private_builder_state_round_trips_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateBuildBuilderStateStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());
        let builder = NodeKeypair::from_secret_bytes([9; 32]);
        let state = BuildBuilderState::new(builder.node_id());
        store.save(&state).await.unwrap();
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded, state);
        let meta = std::fs::metadata(store.path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let parent = std::fs::metadata(store.path().parent().unwrap()).unwrap();
        assert_eq!(parent.permissions().mode() & 0o777, 0o700);
        assert_eq!(meta.gid(), parent.gid());
    }

    #[tokio::test]
    async fn corrupt_unknown_schema_builder_state_is_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateBuildBuilderStateStore::new(dir.path());
        let builder = NodeKeypair::from_secret_bytes([9; 32]);
        let state = BuildBuilderState::new(builder.node_id());
        store.save(&state).await.unwrap();
        std::fs::write(store.path(), b"{ broken").unwrap();
        let error = store.load().await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::StateInconsistent(_))
        ));
        let mut value = serde_json::to_value(&state).unwrap();
        value["schema_version"] = serde_json::json!(99);
        std::fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        let error = store.load().await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::StateInconsistent(_))
        ));
    }
}
