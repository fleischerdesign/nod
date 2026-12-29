//! Shared GitOps rollout state store (`<state>/shared/gitops-rollout.json`).

use async_trait::async_trait;
use std::fs;
use std::path::{Path, PathBuf};

use crate::state::shared::{
    ensure_shared_dir, ensure_state_layout, shared_dir, write_atomic_shared,
};
use nod_domain::errors::NodError;
use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
use nod_domain::rollout::{GitOpsRolloutState, GITOPS_ROLLOUT_SCHEMA_VERSION};

/// Name of the rollout state document inside `<state>/shared`.
pub const ROLLOUT_STATE_FILE: &str = "gitops-rollout.json";

/// Atomic shared store for [`GitOpsRolloutState`].
#[derive(Debug, Clone)]
pub struct JsonGitOpsRolloutStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl JsonGitOpsRolloutStore {
    /// Creates the store inside `<dir>/shared/gitops-rollout.json`.
    pub fn new(dir: &Path) -> Self {
        Self {
            base_dir: Some(dir.to_path_buf()),
            path: shared_dir(dir).join(ROLLOUT_STATE_FILE),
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
impl GitOpsRolloutStatePort for JsonGitOpsRolloutStore {
    async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!(
                        "cannot read GitOps rollout state {}: {error}",
                        self.path.display()
                    ),
                ))
            }
        };
        let mut state = serde_json::from_slice::<GitOpsRolloutState>(&bytes).map_err(|error| {
            NodError::gitops(
                "gitops.rollout_state_invalid",
                format!(
                    "invalid GitOps rollout state {}: {error}",
                    self.path.display()
                ),
            )
        })?;
        state.validate()?;
        if state.schema_version < GITOPS_ROLLOUT_SCHEMA_VERSION {
            state.schema_version = GITOPS_ROLLOUT_SCHEMA_VERSION;
        }
        Ok(Some(state))
    }

    async fn save(&self, state: &GitOpsRolloutState) -> Result<(), NodError> {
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
            ensure_shared_dir(parent).map_err(|error| {
                NodError::internal(format!(
                    "cannot prepare shared directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let mut state = state.clone();
        state.schema_version = GITOPS_ROLLOUT_SCHEMA_VERSION;
        state.normalize();
        state.validate()?;
        let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
            NodError::internal(format!("cannot serialize GitOps rollout state: {error}"))
        })?;
        write_atomic_shared(&self.path, &serialized).map_err(|error| {
            NodError::internal(format!(
                "cannot write GitOps rollout state {}: {error}",
                self.path.display()
            ))
        })
    }

    async fn reset(&self) -> Result<(), NodError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(NodError::internal(format!(
                "cannot reset GitOps rollout state {}: {error}",
                self.path.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::control::ScopeSummary;
    use nod_domain::rollout::GitOpsRolloutPhase;
    use nod_domain::rollout::{
        GitOpsHostRollout, GitOpsHostRolloutState, GITOPS_ROLLOUT_SCHEMA_VERSION,
    };
    use nod_domain::time::from_unix_secs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn sample() -> GitOpsRolloutState {
        let now = from_unix_secs(1_700_000_000);
        GitOpsRolloutState {
            schema_version: GITOPS_ROLLOUT_SCHEMA_VERSION,
            revision: "abc".into(),
            plan_hash: "sha256:plan".into(),
            scope: ScopeSummary {
                targets: vec!["a".into()],
                all: false,
                tag: None,
                role: None,
            },
            authority_epoch: 1,
            phase: GitOpsRolloutPhase::Building,
            wave_index: 0,
            build_groups: Vec::new(),
            build_results: Default::default(),
            hosts: std::collections::BTreeMap::from([(
                "a".into(),
                GitOpsHostRollout {
                    host: "a".into(),
                    state: GitOpsHostRolloutState::Pending,
                    current_closure: None,
                    current_closure_digest: None,
                    current_store_sources: Vec::new(),
                    target_closure: Some("/nix/store/new".into()),
                    detail: None,
                    health: None,
                    last_permit_sequence: 0,
                },
            )]),
            integrations: Default::default(),
            pending_permits: Default::default(),
            waves: vec![vec!["a".into()]],
            plan: None,
            last_error: None,
            started_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn rollout_state_round_trips_atomically_with_shared_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonGitOpsRolloutStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());
        store.save(&sample()).await.unwrap();
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded, sample());
        assert_eq!(
            store.path(),
            &dir.path().join("shared").join(ROLLOUT_STATE_FILE)
        );
        let file_meta = std::fs::metadata(store.path()).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(
            file_meta.gid(),
            std::fs::metadata(dir.path()).unwrap().gid()
        );
        // Temp files are renamed away.
        let leftovers: Vec<_> = std::fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn corrupt_and_inconsistent_state_fail_typed_and_reset_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonGitOpsRolloutStore::new(dir.path());
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(store.path(), b"{ not json").unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.rollout_state_invalid")
        );

        let mut invalid = sample();
        invalid.authority_epoch = 0;
        std::fs::write(store.path(), serde_json::to_vec(&invalid).unwrap()).unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.rollout_state_invalid")
        );

        store.save(&sample()).await.unwrap();
        store.reset().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        store.reset().await.unwrap();
    }

    #[tokio::test]
    async fn rollout_state_schema_two_loads_and_migrates_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonGitOpsRolloutStore::new(dir.path());
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let mut value = serde_json::to_value(sample()).unwrap();
        value["schema_version"] = serde_json::json!(2);
        value.as_object_mut().unwrap().remove("integrations");
        std::fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();

        let loaded = store.load().await.unwrap().expect("schema 2 loads");
        assert_eq!(loaded.schema_version, GITOPS_ROLLOUT_SCHEMA_VERSION);
        assert!(loaded.integrations.is_empty());
        loaded.validate().unwrap();

        store.save(&loaded).await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
        assert_eq!(
            saved["schema_version"],
            serde_json::json!(GITOPS_ROLLOUT_SCHEMA_VERSION)
        );
        assert_eq!(saved["integrations"], serde_json::json!({}));
    }
}
