//! Per-integration lock (ADR-030).
//!
//! A one-shot `nod integration` command and the daemon must not reconcile the
//! same integration at the same time: two writers against one namespace is how
//! a reconciler fights itself. The lock is a file with the owning pid; a lock
//! whose owner is gone, or which is older than an hour, is reclaimed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::state::shared::{
    create_shared_file_new, ensure_shared_dir, ensure_state_layout, shared_dir,
};
use nod_domain::errors::NodError;

/// A lock older than this is abandoned even when its pid is still alive.
const STALE_AFTER: Duration = Duration::from_secs(3600);

/// Held for the duration of one integration reconciliation.
pub struct IntegrationLock {
    path: PathBuf,
}

impl IntegrationLock {
    /// Acquires the lock for `integration` under `<state_dir>/shared/integrations/`.
    pub fn acquire(state_dir: &Path, integration: &str) -> Result<Self, NodError> {
        let valid = !integration.is_empty()
            && integration.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            });
        if !valid {
            return Err(NodError::config(format!(
                "invalid integration name `{integration}` for the lock"
            )));
        }

        let shared = shared_dir(state_dir);
        let directory = shared.join("integrations");
        let legacy_lock = shared.join("providers").join(format!("{integration}.lock"));
        if legacy_lock.exists() {
            if is_stale(&legacy_lock) {
                let _ = fs::remove_file(&legacy_lock);
            } else {
                return Err(NodError::config(format!(
                    "integration `{integration}` is already being reconciled (legacy lock {})",
                    legacy_lock.display()
                )));
            }
        }
        ensure_state_layout(state_dir).map_err(|error| {
            NodError::internal(format!(
                "cannot prepare state directory {}: {error}",
                state_dir.display()
            ))
        })?;
        ensure_shared_dir(&directory).map_err(|error| {
            NodError::internal(format!(
                "cannot create lock directory {}: {error}",
                directory.display()
            ))
        })?;
        let path = directory.join(format!("{integration}.lock"));

        for attempt in 0..2 {
            match create_shared_file_new(&path, format!("{}\n", std::process::id()).as_bytes()) {
                Ok(()) => {
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if attempt == 0 && is_stale(&path) {
                        fs::remove_file(&path).map_err(|error| {
                            NodError::internal(format!(
                                "cannot reclaim stale lock {}: {error}",
                                path.display()
                            ))
                        })?;
                        continue;
                    }
                    return Err(NodError::config(format!(
                        "integration `{integration}` is already being reconciled (lock {})",
                        path.display()
                    )));
                }
                Err(error) => {
                    return Err(NodError::internal(format!(
                        "cannot create lock {}: {error}",
                        path.display()
                    )))
                }
            }
        }

        Err(NodError::internal("lock acquisition loop exhausted"))
    }
}

impl Drop for IntegrationLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Whether a lock file belongs to a dead process or outlived its welcome.
fn is_stale(path: &Path) -> bool {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if !Path::new(&format!("/proc/{pid}")).exists() {
                return true;
            }
        }
    }

    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > STALE_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn a_second_acquire_is_refused_while_the_first_is_alive() {
        let dir = tempfile::tempdir().unwrap();
        let first = IntegrationLock::acquire(dir.path(), "cloudflare").unwrap();
        let lock_path = dir.path().join("shared/integrations/cloudflare.lock");
        let lock_meta = fs::metadata(&lock_path).unwrap();
        assert_eq!(lock_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(lock_meta.gid(), fs::metadata(dir.path()).unwrap().gid());
        let integrations_meta = fs::metadata(dir.path().join("shared/integrations")).unwrap();
        assert_eq!(integrations_meta.permissions().mode() & 0o777, 0o770);
        let second = IntegrationLock::acquire(dir.path(), "cloudflare");
        assert!(second.is_err(), "a live lock must not be taken twice");
        drop(first);

        let again = IntegrationLock::acquire(dir.path(), "cloudflare");
        assert!(again.is_ok(), "the lock is released on drop");
    }

    #[test]
    fn a_dead_owner_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared/integrations");
        fs::create_dir_all(&path).unwrap();
        // A pid that cannot exist: the kernel's pid_max is far below this.
        fs::write(path.join("cloudflare.lock"), "999999999\n").unwrap();

        assert!(IntegrationLock::acquire(dir.path(), "cloudflare").is_ok());
    }

    #[test]
    fn a_live_legacy_lock_still_blocks_and_a_stale_one_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_dir = dir.path().join("shared/providers");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("cloudflare.lock"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        assert!(IntegrationLock::acquire(dir.path(), "cloudflare").is_err());

        fs::write(legacy_dir.join("cloudflare.lock"), "999999999\n").unwrap();
        assert!(IntegrationLock::acquire(dir.path(), "cloudflare").is_ok());
        assert!(!legacy_dir.join("cloudflare.lock").exists());
    }

    #[test]
    fn names_that_could_escape_the_directory_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(IntegrationLock::acquire(dir.path(), "../etc").is_err());
        assert!(IntegrationLock::acquire(dir.path(), "").is_err());
    }
}
