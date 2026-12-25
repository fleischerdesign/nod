//! Atomic schema-versioned campaign state repository under shared state:
//! `<state-dir>/shared/build-campaigns/<campaign-id>.json` (mode 0660).

use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;

use crate::state::shared::{
    ensure_shared_dir, ensure_state_layout, shared_dir, write_atomic_shared,
};
use nod_domain::build::descriptor::CampaignId;
use nod_domain::build::error::BuildError;
use nod_domain::build::state::BuildCampaignState;
use nod_domain::errors::NodError;
use nod_domain::ports::build::BuildCampaignStatePort;

/// Directory name under `<state>/shared` for campaign documents.
pub const BUILD_CAMPAIGNS_DIR: &str = "build-campaigns";

/// Atomic JSON campaign state repository.
#[derive(Debug, Clone)]
pub struct JsonBuildCampaignStore {
    state_root: PathBuf,
}

impl JsonBuildCampaignStore {
    /// Creates a store rooted at `<state-root>/shared/build-campaigns`.
    pub fn new(state_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
        }
    }

    /// The shared campaign directory path.
    pub fn directory(&self) -> PathBuf {
        shared_dir(&self.state_root).join(BUILD_CAMPAIGNS_DIR)
    }

    /// The document path for one campaign id.
    pub fn document_path(&self, campaign_id: &CampaignId) -> Result<PathBuf, NodError> {
        let raw = campaign_id.as_str();
        if raw.is_empty()
            || raw == "."
            || raw == ".."
            || raw.contains('/')
            || raw.contains('\\')
            || raw.chars().any(char::is_control)
        {
            return Err(NodError::build(BuildError::StateInconsistent(format!(
                "campaign id `{raw}` is not a safe state document name"
            ))));
        }
        let mut components = Path::new(raw).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => {}
            _ => {
                return Err(NodError::build(BuildError::StateInconsistent(format!(
                    "campaign id `{raw}` is not a safe state document name"
                ))))
            }
        }
        Ok(self.directory().join(format!("{raw}.json")))
    }
}

fn state_error(context: &str, error: impl std::fmt::Display) -> NodError {
    NodError::build(BuildError::StateInconsistent(format!("{context}: {error}")))
}

#[async_trait]
impl BuildCampaignStatePort for JsonBuildCampaignStore {
    async fn load(&self, campaign_id: &CampaignId) -> Result<Option<BuildCampaignState>, NodError> {
        let path = self.document_path(campaign_id)?;
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(state_error(
                    &format!("cannot read build campaign state {}", path.display()),
                    error,
                ))
            }
        };
        let state: BuildCampaignState = serde_json::from_slice(&bytes).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "corrupt/unknown build campaign state {}: {error}",
                path.display()
            )))
        })?;
        state.validate().map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "invalid build campaign state {}: {error}",
                path.display()
            )))
        })?;
        if &state.campaign_id != campaign_id {
            return Err(NodError::build(BuildError::StateInconsistent(format!(
                "campaign state document {} declares campaign id `{}`",
                path.display(),
                state.campaign_id
            ))));
        }
        Ok(Some(state))
    }

    async fn save(&self, state: &BuildCampaignState) -> Result<(), NodError> {
        state.validate().map_err(NodError::from)?;
        let path = self.document_path(&state.campaign_id)?;
        ensure_state_layout(&self.state_root).map_err(|error| {
            state_error(
                &format!("cannot prepare state layout {}", self.state_root.display()),
                error,
            )
        })?;
        ensure_shared_dir(&self.directory()).map_err(|error| {
            state_error(
                &format!(
                    "cannot prepare build campaign directory {}",
                    self.directory().display()
                ),
                error,
            )
        })?;
        let serialized = serde_json::to_vec_pretty(state).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "cannot serialize build campaign state: {error}"
            )))
        })?;
        write_atomic_shared(&path, &serialized).map_err(|error| {
            state_error(
                &format!("cannot write build campaign state {}", path.display()),
                error,
            )
        })
    }

    async fn delete(&self, campaign_id: &CampaignId) -> Result<bool, NodError> {
        let path = self.document_path(campaign_id)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(state_error(
                &format!("cannot delete build campaign state {}", path.display()),
                error,
            )),
        }
    }

    async fn list(&self) -> Result<Vec<CampaignId>, NodError> {
        let directory = self.directory();
        let mut entries = match tokio::fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(state_error(
                    &format!(
                        "cannot list build campaign directory {}",
                        directory.display()
                    ),
                    error,
                ))
            }
        };
        let mut ids = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(|error| {
            state_error(
                &format!(
                    "cannot list build campaign directory {}",
                    directory.display()
                ),
                error,
            )
        })? {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let stem = name.trim_end_matches(".json");
            let id = CampaignId::parse(stem).map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "invalid campaign state file name `{name}`: {error}"
                )))
            })?;
            ids.push(id);
        }
        ids.sort();
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::build::descriptor::{
        ActionKind, AuthorityId, BuildRequirements, OutputName, PlatformLabel, StepId,
        VerificationMode,
    };
    use nod_domain::build::model::{
        ActionEnvelope, BuildAuthorityPolicy, BuildGraph, BuildOutputSpec, BuildStep, OutputRef,
        SourcePin,
    };
    use nod_domain::build::plan::{BuildPlan, BuildPlanLimits, BuildTrustPolicy};
    use nod_domain::build::BuildSystemId;
    use nod_domain::time::from_unix_secs;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn sample_campaign() -> BuildCampaignState {
        let adapter = BuildSystemId::parse("test").unwrap();
        let graph = BuildGraph::new(
            SourcePin::pinned("rev-1", None, None).unwrap(),
            adapter.clone(),
            "1",
            1,
            vec![BuildStep {
                id: StepId::parse("leaf").unwrap(),
                action: ActionEnvelope::new(
                    adapter.clone(),
                    ActionKind::parse("test.action").unwrap(),
                    1,
                    b"leaf".to_vec(),
                )
                .unwrap(),
                inputs: Vec::new(),
                depends_on: Vec::new(),
                outputs: vec![BuildOutputSpec {
                    name: OutputName::parse("out").unwrap(),
                    expected_identity: None,
                    verification_hints: BTreeMap::new(),
                }],
                requirements: BuildRequirements::for_platform(
                    PlatformLabel::parse("linux").unwrap(),
                ),
                metadata: BTreeMap::new(),
            }],
            vec![OutputRef {
                step_id: StepId::parse("leaf").unwrap(),
                output: OutputName::parse("out").unwrap(),
            }],
            BTreeMap::new(),
            None,
        )
        .unwrap();
        let plan = BuildPlan::new(
            graph.source.clone(),
            adapter,
            "1",
            1,
            graph.digest.clone(),
            graph.targets.clone(),
            VerificationMode::TrustedBuilder,
            Vec::new(),
            Vec::new(),
            BuildTrustPolicy::default(),
            BuildAuthorityPolicy {
                authority_id: AuthorityId::parse("authority-1").unwrap(),
                scope: Vec::new(),
                tenant: None,
                trust_domain: None,
            },
            BuildPlanLimits::default(),
            BTreeMap::new(),
        )
        .unwrap();
        BuildCampaignState::from_plan(
            CampaignId::parse("campaign-1").unwrap(),
            &plan,
            &graph,
            1,
            from_unix_secs(1_700_000_000),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn campaign_state_round_trips_with_shared_permissions_and_listing() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonBuildCampaignStore::new(dir.path().join("state"));
        assert!(store
            .load(&CampaignId::parse("campaign-1").unwrap())
            .await
            .unwrap()
            .is_none());
        assert!(store.list().await.unwrap().is_empty());
        let state = sample_campaign();
        store.save(&state).await.unwrap();
        let path = store
            .document_path(&CampaignId::parse("campaign-1").unwrap())
            .unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o660);
        let dir_meta = std::fs::metadata(path.parent().unwrap()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o770);
        assert_eq!(dir_meta.gid(), std::fs::metadata(dir.path()).unwrap().gid());
        let loaded = store
            .load(&CampaignId::parse("campaign-1").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded, state);
        assert_eq!(
            store.list().await.unwrap(),
            vec![CampaignId::parse("campaign-1").unwrap()]
        );
        // Overwrite atomically and delete idempotently.
        let mut updated = state.clone();
        updated.updated_at = Some(from_unix_secs(1_700_000_100));
        store.save(&updated).await.unwrap();
        assert_eq!(
            store
                .load(&CampaignId::parse("campaign-1").unwrap())
                .await
                .unwrap()
                .unwrap(),
            updated
        );
        assert!(store
            .delete(&CampaignId::parse("campaign-1").unwrap())
            .await
            .unwrap());
        assert!(!store
            .delete(&CampaignId::parse("campaign-1").unwrap())
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn corrupt_unknown_schema_and_mismatched_state_are_typed_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonBuildCampaignStore::new(dir.path());
        let campaign_id = CampaignId::parse("campaign-1").unwrap();
        store.save(&sample_campaign()).await.unwrap();
        let path = store.document_path(&campaign_id).unwrap();

        std::fs::write(&path, b"{ not json").unwrap();
        let error = store.load(&campaign_id).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::StateInconsistent(_))
        ));

        let state = sample_campaign();
        let mut value = serde_json::to_value(&state).unwrap();
        value["schema_version"] = serde_json::json!(99);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let error = store.load(&campaign_id).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::StateInconsistent(_))
        ));

        let mut value = serde_json::to_value(&state).unwrap();
        value["campaign_id"] = serde_json::json!("other-campaign");
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let error = store.load(&campaign_id).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::StateInconsistent(_))
        ));

        assert!(CampaignId::parse("..").is_err());
    }
}
