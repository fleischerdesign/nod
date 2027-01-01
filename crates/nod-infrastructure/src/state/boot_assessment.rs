//! Private target boot assessment state store
//! (`<state>/private/boot-assessment.json`, ADR-099).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use uuid::Uuid;

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, private_dir, PRIVATE_FILE_MODE,
};
use nod_domain::boot_assessment::{
    BootAssessmentState, BOOT_ASSESSMENT_STATE_INVALID_CODE, BOOT_ASSESSMENT_STATE_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::ports::boot_assessment::BootAssessmentStatePort;

/// Name of the private boot assessment state document.
pub const BOOT_ASSESSMENT_STATE_FILE: &str = "boot-assessment.json";
/// Sibling backup of the previous valid document.
pub const BOOT_ASSESSMENT_STATE_BACKUP_FILE: &str = "boot-assessment.json.bak";

/// Atomic private store for [`BootAssessmentState`].
#[derive(Debug, Clone)]
pub struct PrivateBootAssessmentStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl PrivateBootAssessmentStore {
    /// Creates the store inside `<dir>/private/boot-assessment.json`.
    pub fn new(dir: &Path) -> Self {
        Self {
            base_dir: Some(dir.to_path_buf()),
            path: private_dir(dir).join(BOOT_ASSESSMENT_STATE_FILE),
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
    NodError::gitops(BOOT_ASSESSMENT_STATE_INVALID_CODE, detail)
}

#[async_trait]
impl BootAssessmentStatePort for PrivateBootAssessmentStore {
    async fn load(&self) -> Result<Option<BootAssessmentState>, NodError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(state_invalid(format!(
                    "cannot read boot assessment state {}: {error}",
                    self.path.display()
                )))
            }
        };
        let state = serde_json::from_slice::<BootAssessmentState>(&bytes).map_err(|error| {
            state_invalid(format!(
                "invalid boot assessment state {}: {error}",
                self.path.display()
            ))
        })?;
        state.validate()?;
        Ok(Some(state))
    }

    async fn save(&self, state: &BootAssessmentState) -> Result<(), NodError> {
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
        state.schema_version = BOOT_ASSESSMENT_STATE_SCHEMA_VERSION;
        state.validate()?;
        let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
            NodError::internal(format!("cannot serialize boot assessment state: {error}"))
        })?;
        if self.path.exists() {
            let previous = fs::read(&self.path).map_err(|error| {
                NodError::internal(format!(
                    "cannot read previous boot assessment state {}: {error}",
                    self.path.display()
                ))
            })?;
            write_atomic_private_fsynced(&self.backup_path(), &previous).map_err(|error| {
                NodError::internal(format!(
                    "cannot write boot assessment state backup {}: {error}",
                    self.backup_path().display()
                ))
            })?;
        }
        write_atomic_private_fsynced(&self.path, &serialized).map_err(|error| {
            NodError::internal(format!(
                "cannot write boot assessment state {}: {error}",
                self.path.display()
            ))
        })
    }
}

/// Writes `bytes` to a unique temp file, fsyncs the file, renames over the
/// target and fsyncs the parent directory (mode 0600).
fn write_atomic_private_fsynced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("boot-assessment");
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
    use nod_domain::boot_assessment::{
        BootAssessmentOutcome, BootAssessmentOutcomeKind, BOOT_FALLBACK_REASON,
    };
    use nod_domain::time::from_unix_secs;

    #[tokio::test]
    async fn private_boot_assessment_state_round_trips_with_fsync_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateBootAssessmentStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());

        let mut state = BootAssessmentState::new();
        state.push_outcome(BootAssessmentOutcome {
            outcome: BootAssessmentOutcomeKind::BootFallback,
            target_closure: Some("/nix/store/bad".into()),
            booted_closure: Some("/nix/store/good".into()),
            reason_code: Some(BOOT_FALLBACK_REASON.into()),
            detail: None,
            at: from_unix_secs(10),
        });
        store.save(&state).await.unwrap();
        assert_eq!(store.load().await.unwrap().unwrap(), state);
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Saving again keeps the previous valid document in .bak.
        store.save(&state).await.unwrap();
        assert!(store.backup_path().exists());
        let backup: BootAssessmentState =
            serde_json::from_slice(&fs::read(store.backup_path()).unwrap()).unwrap();
        assert_eq!(backup, state);
        let backup_mode = fs::metadata(store.backup_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(backup_mode, 0o600);
    }

    #[tokio::test]
    async fn corrupt_boot_assessment_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivateBootAssessmentStore::new(dir.path());
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), b"{\"schema_version\":99}").unwrap();
        let error = store.load().await.unwrap_err();
        assert!(
            matches!(&error, NodError::GitOps { code, .. } if code == BOOT_ASSESSMENT_STATE_INVALID_CODE),
            "unexpected error: {error:?}"
        );
        fs::write(store.path(), b"{\"schema_version\":1,\"unknown\":true}").unwrap();
        assert!(store.load().await.is_err());
    }
}
