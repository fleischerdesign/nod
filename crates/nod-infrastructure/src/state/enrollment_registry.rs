//! File-backed coordinator enrollment registry store (ADR-092).
//!
//! `<state>/private/enrollment-registry.json` (mode 0600) is read and mutated
//! under an exclusive `flock` on `<state>/private/enrollment.lock` (0600).
//! Saves write a unique temporary file in the private directory, fsync the
//! file, atomically rename over the registry and fsync the directory. A
//! malformed file, unsupported schema version or coordinator/binding mismatch
//! fails closed with `enrollment.invalid_state` and is never overwritten.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nod_domain::enrollment::{
    EnrollmentError, EnrollmentRegistryDocument, ENROLLMENT_REGISTRY_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::ports::enrollment::EnrollmentRegistryStorePort;
use uuid::Uuid;

use super::shared::ensure_private_dir;

/// Default lock wait timeout.
pub const DEFAULT_REGISTRY_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// Lock poll interval.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Test/crash failpoint hook for the durable save sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentStoreFailpoint {
    /// Simulate a crash/failure before the atomic rename (no state change).
    BeforeRename,
    /// Simulate a crash/failure after the rename + directory fsync (state is
    /// committed even though the caller receives a storage error).
    AfterRenameBeforeReturn,
}

/// File-backed coordinator enrollment registry store.
#[derive(Debug)]
pub struct FileEnrollmentRegistryStore {
    path: PathBuf,
    lock_path: PathBuf,
    coordinator_node_id: NodeId,
    tenant: String,
    trust_domain: String,
    lock_timeout: Duration,
    failpoint: Mutex<Option<EnrollmentStoreFailpoint>>,
}

/// Exclusive advisory `flock` guard; closing the file releases the lock.
struct FlockGuard {
    file: File,
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn storage_error() -> NodError {
    NodError::Enrollment(EnrollmentError::Storage)
}

fn invalid_state() -> NodError {
    NodError::Enrollment(EnrollmentError::InvalidState)
}

fn inherit_parent_owner(file: &File, parent: &Path) -> io::Result<()> {
    let metadata = fs::metadata(parent)?;
    let result = unsafe { libc::fchown(file.as_raw_fd(), metadata.uid(), metadata.gid()) };
    if result == 0 {
        Ok(())
    } else {
        // Non-root callers may only be able to chown to a group they belong to
        // (or not at all). Keep the file readable/writable by the creator.
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EPERM) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let _ = inherit_parent_owner(&file, parent);
    Ok(file)
}

fn acquire_flock(path: &Path, timeout: Duration) -> Result<FlockGuard, NodError> {
    let deadline = Instant::now() + timeout;
    let file = open_lock_file(path).map_err(|_| storage_error())?;
    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(FlockGuard { file });
        }
        let error = io::Error::last_os_error();
        let would_block = error.kind() == io::ErrorKind::WouldBlock;
        if !would_block {
            return Err(storage_error());
        }
        if Instant::now() >= deadline {
            return Err(NodError::Enrollment(EnrollmentError::Busy));
        }
        std::thread::sleep(LOCK_POLL_INTERVAL);
    }
}

fn sync_directory(dir: &Path) -> io::Result<()> {
    let file = File::open(dir)?;
    file.sync_all()
}

impl FileEnrollmentRegistryStore {
    /// Creates a store at `<state_dir>/private/enrollment-registry.json`.
    pub fn new(
        state_dir: impl AsRef<Path>,
        coordinator_node_id: NodeId,
        tenant: impl Into<String>,
        trust_domain: impl Into<String>,
    ) -> Self {
        let private = state_dir.as_ref().join("private");
        Self {
            path: private.join("enrollment-registry.json"),
            lock_path: private.join("enrollment.lock"),
            coordinator_node_id,
            tenant: tenant.into(),
            trust_domain: trust_domain.into(),
            lock_timeout: DEFAULT_REGISTRY_LOCK_TIMEOUT,
            failpoint: Mutex::new(None),
        }
    }

    /// Overrides the lock wait timeout (tests).
    pub fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    /// Installs a one-shot failpoint for tests/failure injection.
    pub fn with_failpoint(self, failpoint: Option<EnrollmentStoreFailpoint>) -> Self {
        *self
            .failpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = failpoint;
        self
    }

    /// Path of the persisted registry document.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path of the advisory lock file.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    fn take_failpoint(&self, wanted: EnrollmentStoreFailpoint) -> bool {
        let mut slot = self
            .failpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *slot == Some(wanted) {
            *slot = None;
            true
        } else {
            false
        }
    }

    fn read_document(&self) -> Result<EnrollmentRegistryDocument, NodError> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(EnrollmentRegistryDocument::new(
                    self.coordinator_node_id,
                    self.tenant.clone(),
                    self.trust_domain.clone(),
                ))
            }
            Err(_) => return Err(invalid_state()),
        };
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(invalid_state());
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid_state());
        }
        let raw = fs::read(&self.path).map_err(|_| invalid_state())?;
        let document: EnrollmentRegistryDocument =
            serde_json::from_slice(&raw).map_err(|_| invalid_state())?;
        if document.schema_version != ENROLLMENT_REGISTRY_SCHEMA_VERSION {
            return Err(invalid_state());
        }
        document
            .validate(&self.coordinator_node_id, &self.tenant, &self.trust_domain)
            .map_err(|_| invalid_state())?;
        Ok(document)
    }

    fn save_document(&self, document: &EnrollmentRegistryDocument) -> Result<(), NodError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        ensure_private_dir(parent).map_err(|_| storage_error())?;
        let raw = serde_json::to_vec_pretty(document).map_err(|_| storage_error())?;
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("enrollment-registry.json");
        let temp_path = parent.join(format!(
            ".{file_name}.tmp-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let result = (|| -> Result<(), NodError> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temp_path)
                .map_err(|_| storage_error())?;
            file.write_all(&raw).map_err(|_| storage_error())?;
            file.flush().map_err(|_| storage_error())?;
            file.sync_all().map_err(|_| storage_error())?;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| storage_error())?;
            inherit_parent_owner(&file, parent).map_err(|_| storage_error())?;
            drop(file);
            if self.take_failpoint(EnrollmentStoreFailpoint::BeforeRename) {
                let _ = fs::remove_file(&temp_path);
                return Err(storage_error());
            }
            fs::rename(&temp_path, &self.path).map_err(|_| storage_error())?;
            sync_directory(parent).map_err(|_| storage_error())?;
            if self.take_failpoint(EnrollmentStoreFailpoint::AfterRenameBeforeReturn) {
                return Err(storage_error());
            }
            Ok(())
        })();
        if result.is_err() && temp_path.exists() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }
}

impl EnrollmentRegistryStorePort for FileEnrollmentRegistryStore {
    fn load(&self) -> Result<EnrollmentRegistryDocument, NodError> {
        self.read_document()
    }

    fn transact(
        &self,
        operation: &mut dyn FnMut(&mut EnrollmentRegistryDocument) -> Result<(), NodError>,
    ) -> Result<(), NodError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        ensure_private_dir(parent).map_err(|_| storage_error())?;
        let _guard = acquire_flock(&self.lock_path, self.lock_timeout)?;
        let before = self.read_document()?;
        let mut document = before.clone();
        let operation_result = operation(&mut document);
        if document != before {
            self.save_document(&document)?;
        }
        operation_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::enrollment::{EnrollmentTokenV1, TokenKind};
    use nod_domain::identity::{NodeKeypair, Nonce, Signature};
    use nod_domain::time::{from_unix_secs, now};

    fn coordinator() -> NodeKeypair {
        NodeKeypair::from_secret_bytes([71; 32])
    }

    fn store(dir: &Path, coordinator_id: NodeId) -> FileEnrollmentRegistryStore {
        FileEnrollmentRegistryStore::new(dir, coordinator_id, "acme", "default")
    }

    fn make_token(coordinator: &NodeKeypair, id: &str) -> EnrollmentTokenV1 {
        let mut token = EnrollmentTokenV1 {
            schema_version: 1,
            token_id: id.to_string(),
            kind: TokenKind::SingleDevice,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            coordinator_node_id: coordinator.node_id(),
            issued_by: "user:alice".into(),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_086_400),
            max_uses: 1,
            host_binding: None,
            replaces_node_id: None,
            nonce: Nonce::from_bytes([7; 32]),
            signature: Signature::from_bytes([0; 64]),
        };
        token.sign(coordinator).unwrap();
        token
    }

    #[test]
    fn store_creates_private_files_with_atomic_rename_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = coordinator();
        let store = store(dir.path(), coordinator.node_id());
        assert_eq!(store.load().unwrap().schema_version, 1);
        let token = make_token(&coordinator, &"a".repeat(32));
        store
            .transact(&mut |doc| {
                let (result, _) = doc.issue(&token, now(), 100);
                result.map(|_| ()).map_err(NodError::Enrollment)
            })
            .unwrap();
        let path = store.path();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let private = path.parent().unwrap();
        assert_eq!(
            fs::metadata(private).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let lock = store.lock_path();
        assert_eq!(
            fs::metadata(lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let loaded = store.load().unwrap();
        assert!(loaded.tokens.contains_key(&token.token_id));
        // No temp files remain in the private directory.
        let entries: Vec<String> = fs::read_dir(private)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            !entries.iter().any(|name| name.contains(".tmp-")),
            "{entries:?}"
        );
    }

    #[test]
    fn store_fails_closed_on_malformed_and_mismatched_documents_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = coordinator();
        let store = store(dir.path(), coordinator.node_id());
        let private = dir.path().join("private");
        fs::create_dir_all(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(store.path(), b"{ not json").unwrap();
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            store.load().unwrap_err(),
            NodError::Enrollment(EnrollmentError::InvalidState)
        );
        assert_eq!(fs::read(store.path()).unwrap(), b"{ not json");

        let mut bad_binding = EnrollmentRegistryDocument::new(
            NodeKeypair::from_secret_bytes([99; 32]).node_id(),
            "acme".into(),
            "default".into(),
        );
        bad_binding.schema_version = 1;
        fs::write(store.path(), serde_json::to_vec(&bad_binding).unwrap()).unwrap();
        assert_eq!(
            store.load().unwrap_err(),
            NodError::Enrollment(EnrollmentError::InvalidState)
        );
        let mut wrong_version = bad_binding;
        wrong_version.coordinator_node_id = coordinator.node_id();
        wrong_version.schema_version = 2;
        fs::write(store.path(), serde_json::to_vec(&wrong_version).unwrap()).unwrap();
        assert_eq!(
            store.load().unwrap_err(),
            NodError::Enrollment(EnrollmentError::InvalidState)
        );
    }

    #[test]
    fn store_lock_serializes_sixteen_threads_with_independent_store_instances() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = coordinator();
        let token_id = "b".repeat(32);
        let token = make_token(&coordinator, &token_id);
        let mut handles = Vec::new();
        for _ in 0..16 {
            let path = dir.path().to_path_buf();
            let coordinator_id = coordinator.node_id();
            let token = token.clone();
            handles.push(std::thread::spawn(move || {
                let store =
                    FileEnrollmentRegistryStore::new(&path, coordinator_id, "acme", "default")
                        .with_lock_timeout(Duration::from_secs(10));
                store
                    .transact(&mut |doc| {
                        if doc.tokens.is_empty() {
                            let (result, _) = doc.issue(&token, now(), 100);
                            result.map(|_| ()).map_err(NodError::Enrollment)?;
                        }
                        Ok(())
                    })
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let loaded = store(dir.path(), coordinator.node_id()).load().unwrap();
        assert!(loaded.tokens.contains_key(&token_id));
        assert_eq!(loaded.counters.token_issued, 1);
    }

    #[test]
    fn store_lock_timeout_is_busy_and_failpoints_match_crash_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = coordinator();
        let first = store(dir.path(), coordinator.node_id());
        let token = make_token(&coordinator, &"c".repeat(32));
        // Hold the lock from another store instance while a short-timeout
        // transaction tries to acquire it.
        let path = dir.path().to_path_buf();
        let coordinator_id = coordinator.node_id();
        let token_for_thread = token.clone();
        let holder = std::thread::spawn(move || {
            let store = FileEnrollmentRegistryStore::new(&path, coordinator_id, "acme", "default");
            store
                .transact(&mut |_doc| {
                    std::thread::sleep(Duration::from_millis(300));
                    Ok(())
                })
                .unwrap();
            let _ = token_for_thread;
        });
        std::thread::sleep(Duration::from_millis(50));
        let short =
            store_with_timeout(dir.path(), coordinator.node_id(), Duration::from_millis(80));
        let error = short.transact(&mut |_doc| Ok(())).unwrap_err();
        assert_eq!(error, NodError::Enrollment(EnrollmentError::Busy));
        holder.join().unwrap();

        // Before rename: no state change, retry succeeds once.
        let before_store = store(dir.path(), coordinator.node_id())
            .with_failpoint(Some(EnrollmentStoreFailpoint::BeforeRename));
        let error = before_store
            .transact(&mut |doc| {
                let (result, _) = doc.issue(&token, now(), 100);
                result.map(|_| ()).map_err(NodError::Enrollment)
            })
            .unwrap_err();
        assert_eq!(error, NodError::Enrollment(EnrollmentError::Storage));
        assert!(first.load().unwrap().tokens.is_empty());
        let retry = store(dir.path(), coordinator.node_id());
        retry
            .transact(&mut |doc| {
                let (result, _) = doc.issue(&token, now(), 100);
                result.map(|_| ()).map_err(NodError::Enrollment)
            })
            .unwrap();
        assert!(first.load().unwrap().tokens.contains_key(&token.token_id));

        // After rename: committed state survives the storage error.
        let token2 = make_token(&coordinator, &"d".repeat(32));
        let after_store = store(dir.path(), coordinator.node_id())
            .with_failpoint(Some(EnrollmentStoreFailpoint::AfterRenameBeforeReturn));
        let error = after_store
            .transact(&mut |doc| {
                let (result, _) = doc.issue(&token2, now(), 100);
                result.map(|_| ()).map_err(NodError::Enrollment)
            })
            .unwrap_err();
        assert_eq!(error, NodError::Enrollment(EnrollmentError::Storage));
        assert!(first.load().unwrap().tokens.contains_key(&token2.token_id));
    }

    fn store_with_timeout(
        dir: &Path,
        coordinator_id: NodeId,
        timeout: Duration,
    ) -> FileEnrollmentRegistryStore {
        FileEnrollmentRegistryStore::new(dir, coordinator_id, "acme", "default")
            .with_lock_timeout(timeout)
    }
}
