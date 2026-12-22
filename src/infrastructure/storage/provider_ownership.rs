//! JSON storage for the ownership record (ADR-037).
//!
//! The record lives next to the rollback plan under the reconciler's state
//! directory. It is not a second declaration: if it is missing or unreadable,
//! marker-less resources become foreign and are reported as unowned, which is
//! the safe direction.

use std::path::{Path, PathBuf};

use crate::domain::errors::NodError;
use crate::domain::ownership::Ownership;
use crate::infrastructure::state::shared::{
    ensure_shared_dir, migrate_legacy_shared_state, shared_dir, write_atomic_shared,
};

/// Stores one record per provider under `<state_dir>/shared/providers/`.
pub struct ProviderOwnershipStore {
    base: PathBuf,
    root: PathBuf,
    legacy_root: PathBuf,
}

impl ProviderOwnershipStore {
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
                "invalid provider name `{provider}` for the ownership store"
            )));
        }
        Ok(self.root.join(format!("{provider}.ownership.json")))
    }

    /// Records `ownership`, replacing any previous record for the provider.
    pub fn save(&self, ownership: &Ownership) -> Result<(), NodError> {
        let path = self.path(&ownership.provider)?;
        migrate_legacy_shared_state(&self.base).map_err(|error| {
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
        })
    }

    /// Reads the record for `provider`, when one was written.
    pub fn load(&self, provider: &str) -> Result<Option<Ownership>, NodError> {
        let path = self.path(provider)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let legacy = self.legacy_root.join(
                    path.file_name()
                        .ok_or_else(|| NodError::config("invalid ownership path"))?,
                );
                match std::fs::read_to_string(&legacy) {
                    Ok(raw) => raw,
                    Err(legacy_error) if legacy_error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(None)
                    }
                    Err(legacy_error) => {
                        return Err(NodError::config(format!(
                            "cannot read ownership {}: {legacy_error}",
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

    /// Removes the record for `provider`.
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
                        "cannot remove ownership {}: {error}",
                        candidate.display()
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
pub struct OwnershipFileSink<'a> {
    store: &'a ProviderOwnershipStore,
}

impl<'a> OwnershipFileSink<'a> {
    /// Wraps `store` as a sink.
    pub fn new(store: &'a ProviderOwnershipStore) -> Self {
        Self { store }
    }
}

impl crate::domain::ownership::OwnershipSink for OwnershipFileSink<'_> {
    fn persist(&self, record: &Ownership) -> Result<(), NodError> {
        self.store.save(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ownership::OwnedId;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn record(provider: &str) -> Ownership {
        let mut record = Ownership {
            provider: provider.to_string(),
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
        let store = ProviderOwnershipStore::new(dir.path());
        store.save(&record("authentik")).unwrap();

        let loaded = store.load("authentik").unwrap().expect("recorded");
        assert_eq!(loaded.provider, "authentik");
        assert!(loaded.contains("per-member", "authentik.group", "ada"));
        assert!(!loaded.contains("per-member", "authentik.group", "zoe"));
        assert!(loaded.owns("authentik.application", "static"));

        let state_meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(state_meta.permissions().mode() & 0o7777, 0o750);
        let shared_meta = std::fs::metadata(dir.path().join("shared")).unwrap();
        assert_eq!(shared_meta.permissions().mode() & 0o777, 0o770);
        let providers_meta = std::fs::metadata(dir.path().join("shared/providers")).unwrap();
        assert_eq!(providers_meta.permissions().mode() & 0o777, 0o770);
        assert_eq!(providers_meta.gid(), state_meta.gid());
        let record_meta =
            std::fs::metadata(dir.path().join("shared/providers/authentik.ownership.json"))
                .unwrap();
        assert_eq!(record_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(record_meta.gid(), state_meta.gid());

        store.clear("authentik").unwrap();
        assert!(store.load("authentik").unwrap().is_none());
    }

    #[test]
    fn a_name_that_could_escape_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProviderOwnershipStore::new(dir.path());
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.load("").is_err());
    }
}
