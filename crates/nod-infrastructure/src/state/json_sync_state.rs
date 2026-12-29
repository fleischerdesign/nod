//! JSON state adapter and single-reconciler lock (ADR-028).
//!
//! State is written atomically (temp file + rename) so a crash never leaves a
//! truncated document behind. The lock is a PID file: a second reconciler is
//! refused, and a lock left by a dead process is reclaimed.

use async_trait::async_trait;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::state::shared::{
    create_shared_file_new, ensure_shared_dir, ensure_state_layout, shared_dir, write_atomic_shared,
};
use nod_domain::errors::NodError;
use nod_domain::ports::sync_state::SyncStatePort;
use nod_domain::sync::{SyncState, STATE_VERSION};

/// Name of the state document inside the state directory.
const STATE_FILE: &str = "state.json";

/// Name of the GitOps lock file inside the state directory.
const LOCK_FILE: &str = "sync.lock";

/// Name of the runtime instance lock file inside the shared directory.
const RUNTIME_LOCK_FILE: &str = "runtime.lock";

/// A lock older than this is considered abandoned when the owning process
/// cannot be probed (non-Linux hosts, missing `/proc`).
const LOCK_STALE_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// Stores [`SyncState`] as a versioned JSON document.
#[derive(Debug, Clone)]
pub struct JsonSyncStateStore {
    base_dir: Option<PathBuf>,
    path: PathBuf,
}

impl JsonSyncStateStore {
    /// Creates the store inside `<dir>/shared` (`state.json`).
    pub fn new(dir: &Path) -> Self {
        Self {
            base_dir: Some(dir.to_path_buf()),
            path: shared_dir(dir).join(STATE_FILE),
        }
    }

    /// Creates the store at an explicit document path.
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            base_dir: None,
            path,
        }
    }

    /// The document path, for operator-facing messages.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[async_trait]
impl SyncStatePort for JsonSyncStateStore {
    async fn load(&self) -> Result<Option<SyncState>, NodError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(NodError::internal(format!(
                    "cannot read sync state {}: {e}",
                    self.path.display()
                )))
            }
        };

        let mut state = serde_json::from_slice::<SyncState>(&bytes).map_err(|e| {
            NodError::internal(format!("invalid sync state {}: {e}", self.path.display()))
        })?;
        // A document written by a schema this build does not know is not
        // something to guess at. Older documents are read with defaults; newer
        // ones are treated as no memory at all, which costs one sweep.
        if state.version > STATE_VERSION {
            return Ok(None);
        }
        state.normalize_verified_history();
        state.version = STATE_VERSION;
        Ok(Some(state))
    }

    async fn save(&self, state: &SyncState) -> Result<(), NodError> {
        if let Some(base) = &self.base_dir {
            ensure_state_layout(base).map_err(|e| {
                NodError::internal(format!(
                    "cannot create state directory {}: {e}",
                    base.display()
                ))
            })?;
        }
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            ensure_shared_dir(parent).map_err(|e| {
                NodError::internal(format!(
                    "cannot create state directory {}: {e}",
                    parent.display()
                ))
            })?;
        }

        // The version describes the schema that wrote the document. An older
        // document is read with defaults, so the first save stamps the current
        // version rather than preserving a number that no longer describes it.
        let mut state = state.clone();
        state.version = STATE_VERSION;
        // The age of this document is the age of everything the status
        // command reports, so it is stamped rather than inferred from mtime.
        state.saved_at = Some(nod_domain::sync::now_secs());
        state.normalize_verified_history();
        let serialized = serde_json::to_vec_pretty(&state)
            .map_err(|e| NodError::internal(format!("cannot serialize sync state: {e}")))?;
        write_atomic_shared(&self.path, &serialized).map_err(|e| {
            NodError::internal(format!(
                "cannot write sync state {}: {e}",
                self.path.display()
            ))
        })
    }
}

/// Exclusive ownership of the reconciler for one state directory.
///
/// Dropping the guard removes the lock file. A guard is intentionally not
/// cloneable; ownership is the mutual exclusion.
#[derive(Debug)]
pub struct SyncLock {
    path: PathBuf,
}

impl SyncLock {
    /// `true` when a live reconciler currently holds the lock for `dir`.
    ///
    /// Read-only commands use this to say that the checkout may move
    /// underneath them instead of waiting for the writer.
    pub fn held(dir: &Path) -> bool {
        let path = shared_dir(dir).join(LOCK_FILE);
        path.exists() && !lock_is_stale(&path)
    }

    /// Acquires the lock, reclaiming it when the recorded owner is dead.
    pub fn acquire(dir: &Path) -> Result<Self, NodError> {
        Ok(Self {
            path: acquire_named_lock(dir, LOCK_FILE, "reconciliation")?,
        })
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Exclusive ownership of the daemon runtime for one state directory.
///
/// Every `nod daemon` holds this lock regardless of which optional workers are
/// enabled. It is separate from [`SyncLock`] so a runtime-only daemon does not
/// block `nod sync --once`.
#[derive(Debug)]
pub struct RuntimeLock {
    path: PathBuf,
}

impl RuntimeLock {
    /// `true` when a live daemon runtime holds the lock for `dir`.
    pub fn held(dir: &Path) -> bool {
        let path = shared_dir(dir).join(RUNTIME_LOCK_FILE);
        path.exists() && !lock_is_stale(&path)
    }

    /// Acquires the runtime lock, reclaiming it when the recorded owner is dead.
    pub fn acquire(dir: &Path) -> Result<Self, NodError> {
        Ok(Self {
            path: acquire_named_lock(dir, RUNTIME_LOCK_FILE, "another nod daemon runtime")?,
        })
    }
}

impl Drop for RuntimeLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_named_lock(dir: &Path, name: &str, owner: &str) -> Result<PathBuf, NodError> {
    ensure_state_layout(dir).map_err(|e| {
        NodError::internal(format!(
            "cannot prepare state directory {}: {e}",
            dir.display()
        ))
    })?;

    let path = shared_dir(dir).join(name);
    for attempt in 0..2 {
        match create_shared_file_new(&path, format!("{}\n", std::process::id()).as_bytes()) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt == 0 && lock_is_stale(&path) {
                    fs::remove_file(&path).map_err(|reclaim_error| {
                        NodError::internal(format!(
                            "cannot reclaim stale lock {}: {reclaim_error}",
                            path.display()
                        ))
                    })?;
                    continue;
                }
                return Err(NodError::config(format!(
                    "{owner} holds the lock {}; \
                     remove it only when no nod process is running",
                    path.display()
                )));
            }
            Err(e) => {
                return Err(NodError::internal(format!(
                    "cannot create lock {}: {e}",
                    path.display()
                )))
            }
        }
    }

    Err(NodError::internal("lock acquisition loop exhausted"))
}

/// `true` when the recorded owner is provably gone.
fn lock_is_stale(path: &Path) -> bool {
    let pid = match fs::read_to_string(path) {
        Ok(text) => text.trim().parse::<u32>().ok(),
        Err(_) => None,
    };

    // Linux: a live PID owns a /proc entry. A dead one does not.
    if Path::new("/proc").is_dir() {
        if let Some(pid) = pid {
            return !Path::new(&format!("/proc/{pid}")).exists();
        }
    }

    // Without a probe, fall back to age so an abandoned lock cannot block a
    // host forever.
    match fs::metadata(path).and_then(|meta| meta.modified()) {
        Ok(modified) => SystemTime::now()
            .duration_since(modified)
            .map(|age| age > LOCK_STALE_AFTER)
            .unwrap_or(false),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::sync::SyncState;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[tokio::test]
    async fn state_round_trips_and_missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonSyncStateStore::new(dir.path());
        assert!(store.load().await.unwrap().is_none());

        let mut state = SyncState::new("example/repo", "main");
        state.record_success("abc");
        store.save(&state).await.unwrap();

        let mut loaded = store.load().await.unwrap().unwrap();
        // The store stamps the write time and the schema version, so the round
        // trip is compared on everything else and the stamp is asserted.
        assert!(loaded.saved_at.is_some());
        loaded.saved_at = None;
        assert_eq!(loaded, state);
        assert!(store.path().exists());
        assert!(!store.path().with_extension("json.tmp").exists());
    }

    #[tokio::test]
    async fn schema_two_state_loads_seeds_verified_history_and_saves_as_three() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonSyncStateStore::new(dir.path());
        if let Some(parent) = store.path().parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let old = serde_json::json!({
            "version": 2,
            "repo": "origin/main",
            "branch": "main",
            "last_attempt_rev": null,
            "last_applied_rev": "abc",
            "last_verified_rev": "abc",
            "verified_at": 5,
            "consecutive_failures": 0,
            "backoff_until": null,
            "in_progress": null,
            "hosts": {}
        });
        std::fs::write(store.path(), serde_json::to_vec(&old).unwrap()).unwrap();

        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(loaded.version, STATE_VERSION);
        assert_eq!(loaded.verified_history, vec!["abc".to_string()]);
        store.save(&loaded).await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(saved["version"], STATE_VERSION);
        assert_eq!(saved["verified_history"], serde_json::json!(["abc"]));
    }

    #[tokio::test]
    async fn corrupt_state_is_an_error_not_a_silent_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonSyncStateStore::new(dir.path());
        if let Some(parent) = store.path().parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(store.path(), b"{ not json").unwrap();
        assert!(store.load().await.is_err());
    }

    #[test]
    fn runtime_and_gitops_locks_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeLock::acquire(dir.path()).unwrap();
        assert!(RuntimeLock::acquire(dir.path()).is_err());
        // A runtime-only daemon must not block one-shot sync/apply.
        let sync = SyncLock::acquire(dir.path()).unwrap();
        assert!(SyncLock::held(dir.path()));
        assert!(RuntimeLock::held(dir.path()));
        drop(sync);
        assert!(!SyncLock::held(dir.path()));
        assert!(RuntimeLock::held(dir.path()));
        drop(runtime);
        assert!(!RuntimeLock::held(dir.path()));
    }
    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let first = SyncLock::acquire(dir.path()).unwrap();
        let lock_path = dir.path().join("shared").join(LOCK_FILE);
        let lock_meta = std::fs::metadata(&lock_path).unwrap();
        assert_eq!(lock_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(
            lock_meta.gid(),
            std::fs::metadata(dir.path()).unwrap().gid()
        );
        assert!(SyncLock::acquire(dir.path()).is_err());

        drop(first);
        // A concurrent test thread forking between fork and exec can
        // transiently keep the inherited open file description (and its
        // flock) alive; retry within a bounded deadline.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match SyncLock::acquire(dir.path()) {
                Ok(guard) => {
                    drop(guard);
                    break;
                }
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(error) => panic!("lock released on drop: {error:?}"),
            }
        }
    }

    #[test]
    fn dead_owner_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared").join(LOCK_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"999999999\n").unwrap();
        assert!(SyncLock::acquire(dir.path()).is_ok());
    }

    #[tokio::test]
    async fn state_is_readable_by_other_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonSyncStateStore::new(dir.path());
        store.save(&SyncState::new("repo", "main")).await.unwrap();

        let dir_meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o7777, 0o750);
        let shared_meta = std::fs::metadata(dir.path().join("shared")).unwrap();
        assert_eq!(shared_meta.permissions().mode() & 0o777, 0o770);
        let file_meta = std::fs::metadata(store.path()).unwrap();
        assert_eq!(
            file_meta.permissions().mode() & 0o777,
            0o660,
            "shared state is group-readable and group-writable"
        );
        assert_eq!(file_meta.gid(), dir_meta.gid());
    }
}
