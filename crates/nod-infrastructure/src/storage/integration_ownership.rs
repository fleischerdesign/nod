//! JSON storage for the ownership record (ADR-037).
//!
//! The record lives next to the rollback plan under the reconciler's state
//! directory. It is not a second declaration: if it is missing or unreadable,
//! marker-less resources become foreign and are reported as unowned, which is
//! the safe direction.

use std::path::{Path, PathBuf};

use crate::state::shared::{
    ensure_shared_dir, ensure_state_layout, shared_dir, write_atomic_shared,
};
use nod_domain::errors::NodError;
use nod_domain::ownership::Ownership;

/// Stores one record per integration under `<state_dir>/shared/integrations/`.
pub struct IntegrationOwnershipStore {
    base: PathBuf,
    root: PathBuf,
    legacy_root: PathBuf,
}

impl IntegrationOwnershipStore {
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
                "invalid integration name `{integration}` for the ownership store"
            )));
        }
        Ok(root.join(format!("{integration}.ownership.json")))
    }

    /// Records `ownership`, replacing any previous record for the integration.
    ///
    /// A legacy `<state_dir>/shared/providers/` file is removed after the new
    /// file is written, migrating the record on its next save.
    pub fn save(&self, ownership: &Ownership) -> Result<(), NodError> {
        let path = Self::path_in(&self.root, &ownership.integration)?;
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare ownership directory {}: {error}",
                self.base.display()
            ))
        })?;
        ensure_shared_dir(&self.root).map_err(|error| {
            NodError::config(format!(
                "cannot create ownership directory {}: {error}",
                self.root.display()
            ))
        })?;

        let raw = serde_json::to_vec_pretty(ownership)
            .map_err(|error| NodError::config(format!("cannot serialise ownership: {error}")))?;
        write_atomic_shared(&path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write ownership {}: {error}",
                path.display()
            ))
        })?;
        if let Ok(legacy) = Self::path_in(&self.legacy_root, &ownership.integration) {
            match std::fs::remove_file(&legacy) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::config(format!(
                        "cannot remove legacy ownership {}: {error}",
                        legacy.display()
                    )))
                }
            }
        }
        Ok(())
    }

    /// Reads the record for `integration`, falling back to the legacy
    /// `<state_dir>/shared/providers/` location when the new one is missing.
    pub fn load(&self, integration: &str) -> Result<Option<Ownership>, NodError> {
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
                            "cannot read ownership {}: {error}",
                            legacy.display()
                        )))
                    }
                }
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read ownership {}: {error}",
                    path.display()
                )))
            }
        };
        let ownership: Ownership = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!("invalid ownership {}: {error}", path.display()))
        })?;
        Ok(Some(ownership))
    }

    /// Removes the record for `integration` from both current and legacy paths.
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
                        "cannot remove ownership {}: {error}",
                        path.display()
                    )))
                }
            }
        }
        Ok(())
    }
}

/// Adapts the store to the core's persistence port.
///
/// The store knows where a record lives, not when it must be written - the run
/// decides that. This is the seam the run uses, and keeping it here means the
/// use case depends on the port, never on the file layout.
pub struct IntegrationOwnershipFileSink<'a> {
    store: &'a IntegrationOwnershipStore,
}

impl<'a> IntegrationOwnershipFileSink<'a> {
    /// Wraps `store` as a sink.
    pub fn new(store: &'a IntegrationOwnershipStore) -> Self {
        Self { store }
    }
}

impl nod_domain::ownership::OwnershipSink for IntegrationOwnershipFileSink<'_> {
    fn persist(&self, record: &Ownership) -> Result<(), NodError> {
        self.store.save(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::ownership::OwnedId;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn record(integration: &str) -> Ownership {
        let mut record = Ownership {
            integration: integration.to_string(),
            ..Ownership::default()
        };
        record.rules.insert(
            "per-member".to_string(),
            vec![OwnedId::new("authentik.group", "ada")],
        );
        record.learn("authentik.application", "static");
        record
    }

    #[test]
    fn a_record_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationOwnershipStore::new(dir.path());
        store.save(&record("authentik")).unwrap();

        let loaded = store.load("authentik").unwrap().expect("recorded");
        assert_eq!(loaded.integration, "authentik");
        assert!(loaded.contains("per-member", "authentik.group", "ada"));
        assert!(!loaded.contains("per-member", "authentik.group", "zoe"));
        assert!(loaded.owns("authentik.application", "static"));

        let state_meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(state_meta.permissions().mode() & 0o7777, 0o750);
        let shared_meta = std::fs::metadata(dir.path().join("shared")).unwrap();
        assert_eq!(shared_meta.permissions().mode() & 0o777, 0o770);
        let integrations_meta = std::fs::metadata(dir.path().join("shared/integrations")).unwrap();
        assert_eq!(integrations_meta.permissions().mode() & 0o777, 0o770);
        assert_eq!(integrations_meta.gid(), state_meta.gid());
        let record_meta = std::fs::metadata(
            dir.path()
                .join("shared/integrations/authentik.ownership.json"),
        )
        .unwrap();
        assert_eq!(record_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(record_meta.gid(), state_meta.gid());

        store.clear("authentik").unwrap();
        assert!(store.load("authentik").unwrap().is_none());
    }

    #[test]
    fn a_legacy_providers_record_is_read_and_migrated_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_dir = dir.path().join("shared/providers");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("cloudflare.ownership.json");
        let legacy = serde_json::json!({
            "provider": "cloudflare",
            "created": [{"kind": "dns.record", "id": "a"}]
        });
        std::fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let store = IntegrationOwnershipStore::new(dir.path());
        let loaded = store.load("cloudflare").unwrap().expect("legacy read");
        assert_eq!(loaded.integration, "cloudflare");
        assert!(loaded.owns("dns.record", "a"));

        store.save(&loaded).unwrap();
        let new_path = dir
            .path()
            .join("shared/integrations/cloudflare.ownership.json");
        assert!(new_path.exists(), "save writes the new location");
        assert!(!legacy_path.exists(), "save removes the legacy record");
        let loaded = store.load("cloudflare").unwrap().expect("new read");
        assert_eq!(loaded.integration, "cloudflare");
    }

    #[test]
    fn two_integrations_with_the_same_adapter_name_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationOwnershipStore::new(dir.path());
        let mut first = record("cloudflare-prod");
        first.learn("dns.record", "prod");
        let mut second = record("cloudflare-staging");
        second.learn("dns.record", "staging");
        store.save(&first).unwrap();
        store.save(&second).unwrap();
        assert!(store
            .load("cloudflare-prod")
            .unwrap()
            .unwrap()
            .owns("dns.record", "prod"));
        assert!(store
            .load("cloudflare-staging")
            .unwrap()
            .unwrap()
            .owns("dns.record", "staging"));
    }

    #[test]
    fn a_name_that_could_escape_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationOwnershipStore::new(dir.path());
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.load("").is_err());
    }
}
