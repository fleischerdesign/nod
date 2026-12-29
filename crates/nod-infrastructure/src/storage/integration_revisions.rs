//! JSON storage for verified integration declaration history (ADR-089).
//!
//! One versioned document per integration lives next to its ownership record
//! and rollback plan under `<state_dir>/shared/integrations/` as
//! `<name>.revisions.json`. It is written atomically with the same
//! permissions and directory discipline as the other integration state files
//! and never contains credential values.

use std::path::{Path, PathBuf};

use crate::state::shared::{
    ensure_shared_dir, ensure_state_layout, shared_dir, write_atomic_shared,
};
use nod_domain::errors::NodError;
use nod_domain::integration_revision::{
    IntegrationRevisionHistory, INTEGRATION_REVISION_HISTORY_VERSION,
};

/// Stores one verified declaration history per integration.
pub struct IntegrationRevisionStore {
    base: PathBuf,
    root: PathBuf,
}

impl IntegrationRevisionStore {
    /// Builds a store rooted at `state_dir`.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            base: state_dir.to_path_buf(),
            root: shared_dir(state_dir).join("integrations"),
        }
    }

    /// The history file for one integration, refusing names that escape root.
    fn path_in(root: &Path, integration: &str) -> Result<PathBuf, NodError> {
        let valid = !integration.is_empty()
            && integration.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            });
        if !valid {
            return Err(NodError::config(format!(
                "invalid integration name `{integration}` for the revision history store"
            )));
        }
        Ok(root.join(format!("{integration}.revisions.json")))
    }

    /// Records `history` atomically, replacing any previous document.
    pub fn save(&self, history: &IntegrationRevisionHistory) -> Result<(), NodError> {
        let path = Self::path_in(&self.root, &history.integration)?;
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare revision history directory {}: {error}",
                self.base.display()
            ))
        })?;
        ensure_shared_dir(&self.root).map_err(|error| {
            NodError::config(format!(
                "cannot create revision history directory {}: {error}",
                self.root.display()
            ))
        })?;
        let mut normalized = history.clone();
        normalized.version = INTEGRATION_REVISION_HISTORY_VERSION;
        normalized.normalize();
        let raw = serde_json::to_vec_pretty(&normalized).map_err(|error| {
            NodError::config(format!("cannot serialise revision history: {error}"))
        })?;
        write_atomic_shared(&path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write revision history {}: {error}",
                path.display()
            ))
        })
    }

    /// Reads the history for `integration`, or `None` when absent.
    pub fn load(&self, integration: &str) -> Result<Option<IntegrationRevisionHistory>, NodError> {
        let path = Self::path_in(&self.root, integration)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read revision history {}: {error}",
                    path.display()
                )))
            }
        };
        let mut history: IntegrationRevisionHistory =
            serde_json::from_str(&raw).map_err(|error| {
                NodError::config(format!(
                    "invalid revision history {}: {error}",
                    path.display()
                ))
            })?;
        if history.version > INTEGRATION_REVISION_HISTORY_VERSION {
            return Err(NodError::config(format!(
                "unsupported revision history version {} in {} (this build understands {INTEGRATION_REVISION_HISTORY_VERSION})",
                history.version,
                path.display()
            )));
        }
        if history.integration != integration {
            return Err(NodError::config(format!(
                "revision history {} names integration `{}` instead of `{integration}`",
                path.display(),
                history.integration
            )));
        }
        history.version = INTEGRATION_REVISION_HISTORY_VERSION;
        history.normalize();
        Ok(Some(history))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::desired::Desired;
    use nod_domain::integration_revision::{
        IntegrationVerifiedRevision, INTEGRATION_REVISION_HISTORY_LIMIT,
    };
    use nod_domain::policy::Policy;
    use nod_domain::provider::{DesiredResource, IntegrationFailurePolicy, IntegrationOrder};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn revision(revision: &str) -> IntegrationVerifiedRevision {
        IntegrationVerifiedRevision {
            revision: revision.to_string(),
            verified_at: 1_700_000_000,
            command: PathBuf::from("/usr/bin/provider"),
            settings: serde_json::json!({"zone": "example.com"}),
            desired: Desired {
                resources: vec![DesiredResource {
                    kind: "dns.record".into(),
                    id: "one".into(),
                    attributes: serde_json::json!({"content": "1.2.3.4"}),
                }],
                absent: Vec::new(),
                derive: Vec::new(),
            },
            apply: true,
            interval_secs: 300,
            timeout_secs: 60,
            order: IntegrationOrder::BeforeHosts,
            env: vec!["TOKEN".into()],
            env_files: vec![PathBuf::from("/run/secrets/a.env")],
            policy: Policy {
                protect: vec!["one".into()],
                max_deletions: 2,
            },
            depends_on: Vec::new(),
            failure_policy: IntegrationFailurePolicy::Continue,
            runs_on: Some("node-a".into()),
        }
    }

    #[test]
    fn revision_history_round_trips_with_shared_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationRevisionStore::new(dir.path());
        let mut history = IntegrationRevisionHistory::new("cloudflare");
        history.record(revision("rev1"));
        store.save(&history).unwrap();

        let loaded = store.load("cloudflare").unwrap().expect("history");
        assert_eq!(loaded, history);
        let path = dir
            .path()
            .join("shared/integrations/cloudflare.revisions.json");
        let state_meta = std::fs::metadata(dir.path()).unwrap();
        let file_meta = std::fs::metadata(&path).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(file_meta.gid(), state_meta.gid());
        let integrations_meta = std::fs::metadata(dir.path().join("shared/integrations")).unwrap();
        assert_eq!(integrations_meta.permissions().mode() & 0o777, 0o770);
    }

    #[test]
    fn revision_history_bounds_entries_and_rejects_unknown_versions() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationRevisionStore::new(dir.path());
        let mut history = IntegrationRevisionHistory::new("cloudflare");
        for index in 0..(INTEGRATION_REVISION_HISTORY_LIMIT + 2) {
            history.record(revision(&format!("rev{index}")));
        }
        store.save(&history).unwrap();
        let loaded = store.load("cloudflare").unwrap().unwrap();
        assert_eq!(loaded.entries.len(), INTEGRATION_REVISION_HISTORY_LIMIT);

        let path = dir
            .path()
            .join("shared/integrations/cloudflare.revisions.json");
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw["version"] = serde_json::json!(99);
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let error = store.load("cloudflare").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported revision history version"),
            "{error}"
        );
    }

    #[test]
    fn revision_history_refuses_names_that_escape_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationRevisionStore::new(dir.path());
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.load("").is_err());
    }
}
