//! JSON storage for integration rollback plans (ADR-030).
//!
//! A plan is a record of what was applied, kept under the reconciler's state
//! directory. It is not a second declaration: if it is missing, nothing is
//! rolled back, and the desired state stays the only truth.

use std::path::{Path, PathBuf};

use crate::state::shared::{
    ensure_shared_dir, ensure_state_layout, shared_dir, write_atomic_shared,
};
use nod_domain::errors::NodError;
use nod_domain::provider::RollbackPlan;

/// Stores one plan per integration under `<state_dir>/shared/integrations/`.
pub struct IntegrationPlanStore {
    base: PathBuf,
    root: PathBuf,
    legacy_root: PathBuf,
}

impl IntegrationPlanStore {
    /// Builds a store rooted at `state_dir`.
    pub fn new(state_dir: &Path) -> Self {
        let shared = shared_dir(state_dir);
        Self {
            base: state_dir.to_path_buf(),
            root: shared.join("integrations"),
            legacy_root: shared.join("providers"),
        }
    }

    /// The file for one integration, refusing names that could escape the root.
    fn path_in(root: &Path, integration: &str) -> Result<PathBuf, NodError> {
        let valid = !integration.is_empty()
            && integration.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            });
        if !valid {
            return Err(NodError::config(format!(
                "invalid integration name `{integration}` for the plan store"
            )));
        }
        Ok(root.join(format!("{integration}.json")))
    }

    /// Records `plan`, replacing any previous plan for the same integration.
    pub fn save(&self, plan: &RollbackPlan) -> Result<(), NodError> {
        let path = Self::path_in(&self.root, &plan.integration)?;
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare plan directory {}: {error}",
                self.base.display()
            ))
        })?;
        ensure_shared_dir(&self.root).map_err(|error| {
            NodError::config(format!(
                "cannot create plan directory {}: {error}",
                self.root.display()
            ))
        })?;

        let raw = serde_json::to_vec_pretty(plan)
            .map_err(|error| NodError::config(format!("cannot serialise plan: {error}")))?;
        write_atomic_shared(&path, &raw).map_err(|error| {
            NodError::config(format!("cannot write plan {}: {error}", path.display()))
        })?;
        if let Ok(legacy) = Self::path_in(&self.legacy_root, &plan.integration) {
            match std::fs::remove_file(&legacy) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::config(format!(
                        "cannot remove legacy plan {}: {error}",
                        legacy.display()
                    )))
                }
            }
        }
        Ok(())
    }

    /// Reads the plan for `integration`, falling back to the legacy
    /// `<state_dir>/shared/providers/` location when the new one is missing.
    pub fn load(&self, integration: &str) -> Result<Option<RollbackPlan>, NodError> {
        let path = Self::path_in(&self.root, integration)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let legacy = Self::path_in(&self.legacy_root, integration)?;
                match std::fs::read_to_string(&legacy) {
                    Ok(raw) => raw,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => {
                        return Err(NodError::config(format!(
                            "cannot read plan {}: {error}",
                            legacy.display()
                        )))
                    }
                }
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read plan {}: {error}",
                    path.display()
                )))
            }
        };
        let plan: RollbackPlan = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!("invalid plan {}: {error}", path.display()))
        })?;
        Ok(Some(plan))
    }

    /// Removes the plan for `integration` from both current and legacy paths.
    pub fn clear(&self, integration: &str) -> Result<(), NodError> {
        for path in [
            Self::path_in(&self.root, integration)?,
            Self::path_in(&self.legacy_root, integration)?,
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::config(format!(
                        "cannot remove plan {}: {error}",
                        path.display()
                    )))
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::provider::{Change, ChangeKind, DesiredResource, InverseChange};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn plan(integration: &str) -> RollbackPlan {
        RollbackPlan {
            integration: integration.to_string(),
            applied_at: 1_700_000_000,
            changes: vec![InverseChange {
                change: Change {
                    kind: ChangeKind::Delete,
                    owned: true,
                    destructive: true,
                    resource: DesiredResource {
                        kind: "dns.record".to_string(),
                        id: "one".to_string(),
                        attributes: serde_json::json!({ "content": "1.2.3.4" }),
                    },
                    expected: None,
                },
                expected: None,
            }],
            revision: None,
        }
    }

    #[test]
    fn a_plan_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationPlanStore::new(dir.path());
        store.save(&plan("cloudflare")).unwrap();

        let loaded = store.load("cloudflare").unwrap().expect("recorded");
        assert_eq!(loaded.integration, "cloudflare");
        assert_eq!(loaded.changes.len(), 1);

        let state_meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(state_meta.permissions().mode() & 0o7777, 0o750);
        let shared_meta = std::fs::metadata(dir.path().join("shared")).unwrap();
        assert_eq!(shared_meta.permissions().mode() & 0o777, 0o770);
        let integrations_meta = std::fs::metadata(dir.path().join("shared/integrations")).unwrap();
        assert_eq!(integrations_meta.permissions().mode() & 0o777, 0o770);
        assert_eq!(integrations_meta.gid(), state_meta.gid());
        let plan_meta =
            std::fs::metadata(dir.path().join("shared/integrations/cloudflare.json")).unwrap();
        assert_eq!(plan_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(plan_meta.gid(), state_meta.gid());

        store.clear("cloudflare").unwrap();
        assert!(store.load("cloudflare").unwrap().is_none());
    }

    #[test]
    fn a_legacy_providers_plan_is_read_and_migrated_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_dir = dir.path().join("shared/providers");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("cloudflare.json");
        let legacy = serde_json::json!({
            "provider": "cloudflare",
            "applied_at": 1,
            "changes": []
        });
        std::fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let store = IntegrationPlanStore::new(dir.path());
        let loaded = store.load("cloudflare").unwrap().expect("legacy read");
        assert_eq!(loaded.integration, "cloudflare");

        store.save(&loaded).unwrap();
        assert!(dir
            .path()
            .join("shared/integrations/cloudflare.json")
            .exists());
        assert!(!legacy_path.exists());
    }

    #[test]
    fn a_name_that_could_escape_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationPlanStore::new(dir.path());
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.load("").is_err());
    }
}
