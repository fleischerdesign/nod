//! JSON storage for provider rollback plans (ADR-030).
//!
//! A plan is a record of what was applied, kept under the reconciler's state
//! directory. It is not a second declaration: if it is missing, nothing is
//! rolled back, and the desired state stays the only truth.

use std::path::{Path, PathBuf};

use crate::domain::errors::NodError;
use crate::domain::provider::RollbackPlan;
use crate::infrastructure::state::shared::{
    ensure_shared_dir, migrate_legacy_shared_state, shared_dir, write_atomic_shared,
};

/// Stores one plan per provider under `<state_dir>/shared/providers/`.
pub struct ProviderPlanStore {
    base: PathBuf,
    root: PathBuf,
    legacy_root: PathBuf,
}

impl ProviderPlanStore {
    /// Builds a store rooted at `state_dir`.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            base: state_dir.to_path_buf(),
            root: shared_dir(state_dir).join("providers"),
            legacy_root: state_dir.join("providers"),
        }
    }

    /// The file for one provider, refusing names that could escape the root.
    fn path(&self, provider: &str) -> Result<PathBuf, NodError> {
        let valid = !provider.is_empty()
            && provider.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            });
        if !valid {
            return Err(NodError::config(format!(
                "invalid provider name `{provider}` for the plan store"
            )));
        }
        Ok(self.root.join(format!("{provider}.json")))
    }

    /// Records `plan`, replacing any previous plan for the same provider.
    pub fn save(&self, plan: &RollbackPlan) -> Result<(), NodError> {
        let path = self.path(&plan.provider)?;
        migrate_legacy_shared_state(&self.base).map_err(|error| {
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
        })
    }

    /// Reads the plan for `provider`, when one was recorded.
    pub fn load(&self, provider: &str) -> Result<Option<RollbackPlan>, NodError> {
        let path = self.path(provider)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let legacy = self.legacy_root.join(
                    path.file_name()
                        .ok_or_else(|| NodError::config("invalid plan path"))?,
                );
                match std::fs::read_to_string(&legacy) {
                    Ok(raw) => raw,
                    Err(legacy_error) if legacy_error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(None)
                    }
                    Err(legacy_error) => {
                        return Err(NodError::config(format!(
                            "cannot read plan {}: {legacy_error}",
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

    /// Removes the plan for `provider` after a completed rollback.
    pub fn clear(&self, provider: &str) -> Result<(), NodError> {
        let path = self.path(provider)?;
        let legacy = self
            .legacy_root
            .join(path.file_name().unwrap_or_else(|| path.as_os_str()));
        for candidate in [path, legacy] {
            match std::fs::remove_file(&candidate) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::config(format!(
                        "cannot remove plan {}: {error}",
                        candidate.display()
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
    use crate::domain::provider::{Change, ChangeKind, DesiredResource, InverseChange};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn plan(provider: &str) -> RollbackPlan {
        RollbackPlan {
            provider: provider.to_string(),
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
                },
                expected: None,
            }],
        }
    }

    #[test]
    fn a_plan_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProviderPlanStore::new(dir.path());
        store.save(&plan("cloudflare")).unwrap();

        let loaded = store.load("cloudflare").unwrap().expect("recorded");
        assert_eq!(loaded.provider, "cloudflare");
        assert_eq!(loaded.changes.len(), 1);

        let state_meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(state_meta.permissions().mode() & 0o7777, 0o750);
        let shared_meta = std::fs::metadata(dir.path().join("shared")).unwrap();
        assert_eq!(shared_meta.permissions().mode() & 0o777, 0o770);
        let providers_meta = std::fs::metadata(dir.path().join("shared/providers")).unwrap();
        assert_eq!(providers_meta.permissions().mode() & 0o777, 0o770);
        assert_eq!(providers_meta.gid(), state_meta.gid());
        let plan_meta =
            std::fs::metadata(dir.path().join("shared/providers/cloudflare.json")).unwrap();
        assert_eq!(plan_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(plan_meta.gid(), state_meta.gid());

        store.clear("cloudflare").unwrap();
        assert!(store.load("cloudflare").unwrap().is_none());
    }

    #[test]
    fn a_name_that_could_escape_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProviderPlanStore::new(dir.path());
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.load("").is_err());
    }
}
