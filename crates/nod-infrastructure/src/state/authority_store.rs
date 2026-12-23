//! File-backed desired-state authority/lease state (`<state>/private/authority-state.json`).

use std::fs;
use std::path::{Path, PathBuf};

use nod_domain::authority::AuthorityState;
use nod_domain::errors::NodError;
use nod_domain::ports::authority::AuthorityStateStorePort;

use crate::state::shared::{ensure_state_layout, private_dir, write_atomic_private};

/// Private authority state store with mode 0600 and atomic replace.
#[derive(Debug, Clone)]
pub struct PrivateAuthorityStore {
    base: PathBuf,
    path: PathBuf,
}

impl PrivateAuthorityStore {
    /// Builds a store rooted at `state_dir`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let base = state_dir.as_ref().to_path_buf();
        let path = private_dir(&base).join("authority-state.json");
        Self { base, path }
    }

    /// Path of the persisted authority state.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_layout(&self) -> Result<(), NodError> {
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state layout {}: {error}",
                self.base.display()
            ))
        })
    }
}

impl AuthorityStateStorePort for PrivateAuthorityStore {
    fn load(&self) -> Result<AuthorityState, NodError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AuthorityState::default())
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read authority state {}: {error}",
                    self.path.display()
                )))
            }
        };
        serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "invalid authority state {}: {error}",
                self.path.display()
            ))
        })
    }

    fn save(&self, state: &AuthorityState) -> Result<(), NodError> {
        self.ensure_layout()?;
        let raw = serde_json::to_vec_pretty(state).map_err(|error| {
            NodError::config(format!("cannot serialize authority state: {error}"))
        })?;
        write_atomic_private(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write authority state {}: {error}",
                self.path.display()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::authority::DesiredStateIntent;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::time::from_unix_secs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn authority_state_round_trips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateAuthorityStore::new(dir.path());
        let mut state = AuthorityState::new(Some("acme".into()), Some("default".into()));
        let signer = NodeKeypair::from_secret_bytes([4; 32]).node_id();
        state
            .apply_desired_state(
                DesiredStateIntent {
                    version: 1,
                    authority_epoch: 1,
                    tenant: Some("acme".into()),
                    trust_domain: Some("default".into()),
                    revision: "rev-1".into(),
                    digest: "a".repeat(64),
                    signer,
                },
                from_unix_secs(1_700_000_000),
            )
            .unwrap();
        store.save(&state).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(store.load().unwrap(), state);
    }
}
