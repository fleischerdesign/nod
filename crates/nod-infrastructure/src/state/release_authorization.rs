//! Private target customer authorization state store
//! (`<state>/private/release-authorizations.json`, ADR-091).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use uuid::Uuid;

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, private_dir, PRIVATE_FILE_MODE,
};
use nod_domain::errors::NodError;
use nod_domain::ports::release_authorization::ReleaseAuthorizationStatePort;
use nod_domain::release_authorization::{
    AuthorizationError, ReleaseAuthorizationState, RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION,
};

/// Name of the private authorization state document.
pub const RELEASE_AUTHORIZATION_STATE_FILE: &str = "release-authorizations.json";
/// Sibling backup of the previous valid document.
pub const RELEASE_AUTHORIZATION_STATE_BACKUP_FILE: &str = "release-authorizations.json.bak";

/// Atomic private store for [`ReleaseAuthorizationState`].
#[derive(Debug, Clone)]
pub struct PrivateReleaseAuthorizationStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl PrivateReleaseAuthorizationStore {
    /// Creates the store inside `<dir>/private/release-authorizations.json`.
    pub fn new(dir: &Path) -> Self {
        Self {
            base_dir: Some(dir.to_path_buf()),
            path: private_dir(dir).join(RELEASE_AUTHORIZATION_STATE_FILE),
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

    /// The backup document path.
    pub fn backup_path(&self) -> PathBuf {
        let mut raw = self.path.as_os_str().to_os_string();
        raw.push(".bak");
        PathBuf::from(raw)
    }
}

fn state_invalid(detail: impl Into<String>) -> NodError {
    AuthorizationError::StateInvalid(detail.into()).into()
}

#[async_trait]
impl ReleaseAuthorizationStatePort for PrivateReleaseAuthorizationStore {
    async fn load(&self) -> Result<Option<ReleaseAuthorizationState>, NodError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(state_invalid(format!(
                    "cannot read release authorization state {}: {error}",
                    self.path.display()
                )))
            }
        };
        let state =
            serde_json::from_slice::<ReleaseAuthorizationState>(&bytes).map_err(|error| {
                state_invalid(format!(
                    "invalid release authorization state {}: {error}",
                    self.path.display()
                ))
            })?;
        state
            .validate()
            .map_err(|error| state_invalid(error.to_string()))?;
        Ok(Some(state))
    }

    async fn save(&self, state: &ReleaseAuthorizationState) -> Result<(), NodError> {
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
        state.schema_version = RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION;
        state
            .validate()
            .map_err(|error| state_invalid(error.to_string()))?;
        let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
            NodError::internal(format!("cannot serialize authorization state: {error}"))
        })?;
        if self.path.exists() {
            let previous = fs::read(&self.path).map_err(|error| {
                NodError::internal(format!(
                    "cannot read previous authorization state {}: {error}",
                    self.path.display()
                ))
            })?;
            write_atomic_private_fsynced(&self.backup_path(), &previous).map_err(|error| {
                NodError::internal(format!(
                    "cannot write authorization state backup {}: {error}",
                    self.backup_path().display()
                ))
            })?;
        }
        write_atomic_private_fsynced(&self.path, &serialized).map_err(|error| {
            NodError::internal(format!(
                "cannot write release authorization state {}: {error}",
                self.path.display()
            ))
        })
    }
}

/// Writes `bytes` to a unique temp file, fsyncs file, renames over target and
/// fsyncs the parent directory (mode 0600).
fn write_atomic_private_fsynced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("release-auth");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        let dir = File::open(parent)?;
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::identity::Nonce;
    use nod_domain::node_config::GitOpsPullAction;
    use nod_domain::release_authorization::{
        AuthorizationEntry, AuthorizationKeyId, AuthorizationPolicy, ReleaseAuthorization,
    };
    use nod_domain::time::{from_unix_secs, now};
    use std::os::unix::fs::PermissionsExt;

    fn state_with_release() -> ReleaseAuthorizationState {
        let now = from_unix_secs(1_800_000_000);
        let mut auth = ReleaseAuthorization {
            schema_version: 1,
            authorization_id: "auth-1".into(),
            nonce: Nonce::from_bytes([1; 32]),
            release: 1,
            revision: "rev".into(),
            tenant: None,
            trust_domain: None,
            entries: vec![AuthorizationEntry {
                target_host: "target-a".into(),
                closure: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target".into(),
                closure_digest: "a".repeat(64),
            }],
            actions: vec![GitOpsPullAction::Switch],
            issued_at: now,
            expires_at: now + chrono::Duration::days(30),
            signatures: Vec::new(),
        };
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        auth.sign(&key).unwrap();
        let policy = AuthorizationPolicy {
            keys: vec![AuthorizationKeyId::new(key.node_id())],
            max_validity_days: 30,
            tenant: None,
            trust_domain: None,
        };
        let verified = auth.verify_document(&policy, now).unwrap();
        let binding = auth.binding_for("target-a").unwrap();
        let mut state = ReleaseAuthorizationState::new("target-a", now);
        state.record_acceptance(&auth, &verified, binding, now);
        state.queue_authorization("permit-1", &auth, now).unwrap();
        state
    }

    #[tokio::test]
    async fn private_authorization_state_round_trips_with_fsync_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateReleaseAuthorizationStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());
        let state = state_with_release();
        store.save(&state).await.unwrap();
        assert_eq!(store.load().await.unwrap().unwrap(), state);
        let meta = fs::metadata(store.path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let parent = fs::metadata(dir.path().join("private")).unwrap();
        assert_eq!(parent.permissions().mode() & 0o777, 0o700);

        // Saving again keeps the previous valid document in .bak.
        let mut next = state.clone();
        next.queue_authorization("permit-2", &state.queued[0].authorization, now())
            .unwrap();
        store.save(&next).await.unwrap();
        let backup = store.backup_path();
        assert!(backup.exists());
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let loaded_backup: ReleaseAuthorizationState =
            serde_json::from_slice(&fs::read(&backup).unwrap()).unwrap();
        assert_eq!(loaded_backup, state);
        let entries: Vec<_> = fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 2, "unexpected temp files: {entries:?}");
    }

    #[tokio::test]
    async fn corrupt_or_incoherent_state_fails_typed() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateReleaseAuthorizationStore::new(dir.path());
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), b"{ broken").unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(&error, NodError::Authorization { code, .. } if code == "authorization.state_invalid"),
            "{error:?}"
        );
        let mut value = serde_json::to_value(state_with_release()).unwrap();
        value["schema_version"] = serde_json::json!(2);
        fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(&error, NodError::Authorization { code, .. } if code == "authorization.state_invalid"),
            "{error:?}"
        );
    }
}
