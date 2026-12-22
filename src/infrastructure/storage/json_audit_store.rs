//! JSON audit store adapter (v4).
//!
//! The file is a versioned document `{"version":4,"entries":[...]}` written
//! atomically (unique temp file + rename) with mode 0660 and the state
//! directory's group so operators in the service group share it. `record`
//! holds a blocking `flock` across read/append/write so concurrent writers
//! never lose entries; `entries` reads newest-first with optional host filter
//! and count cap. A missing file reads as an empty history; a corrupt or
//! unsupported document is a configuration error and is never overwritten.

use async_trait::async_trait;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::domain::audit::AuditEntry;
use crate::domain::errors::NodError;
use crate::domain::ports::audit_store::AuditStorePort;
use crate::infrastructure::state::shared::{open_shared_lock, write_atomic_shared};

/// On-disk audit history format version.
pub const AUDIT_FORMAT_VERSION: u32 = 4;
/// Older v3 documents remain readable (actor may include the optional agent).
const AUDIT_FORMAT_VERSION_V3: u32 = 3;
/// Older v2 documents remain readable (the new actor/run_id fields default).
const AUDIT_FORMAT_VERSION_V2: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
struct AuditFile {
    version: u32,
    entries: Vec<AuditEntry>,
}

/// Audit history backed by a versioned JSON document.
pub struct JsonAuditStore {
    path: PathBuf,
}

impl JsonAuditStore {
    /// Builds a store at the platform history path
    /// (`$HOME/.local/share/nod/history.json`), falling back to a `.nod/`
    /// directory in the current working directory when `$HOME` is unset.
    pub fn new() -> Self {
        Self {
            path: Self::default_path(),
        }
    }

    /// Builds a store at `NOD_AUDIT_PATH` when it is set and non-empty, else
    /// at the platform history path.
    pub fn from_env() -> Self {
        match std::env::var_os("NOD_AUDIT_PATH") {
            Some(path) if !path.is_empty() => Self::at(PathBuf::from(path)),
            _ => Self::new(),
        }
    }

    /// The file this store reads and appends to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The lock file guarding concurrent appends.
    pub fn lock_path(&self) -> PathBuf {
        self.path.with_extension("lock")
    }

    /// Builds a store pointed at an explicit `path`.
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The default history file location.
    fn default_path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        if home == "." {
            PathBuf::from(".").join(".nod").join("history.json")
        } else {
            PathBuf::from(&home)
                .join(".local")
                .join("share")
                .join("nod")
                .join("history.json")
        }
    }

    /// Reads the whole history (empty when the file is absent).
    fn read(&self) -> Result<Vec<AuditEntry>, NodError> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path).map_err(|e| {
            NodError::config(format!(
                "cannot read history {}: {}",
                self.path.display(),
                e
            ))
        })?;
        let parsed: AuditFile = serde_json::from_str(&raw).map_err(|e| {
            NodError::config(format!("corrupt history {}: {}", self.path.display(), e))
        })?;
        if parsed.version != AUDIT_FORMAT_VERSION
            && parsed.version != AUDIT_FORMAT_VERSION_V3
            && parsed.version != AUDIT_FORMAT_VERSION_V2
        {
            return Err(NodError::config(format!(
                "unsupported history version {} in {} (expected {})",
                parsed.version,
                self.path.display(),
                AUDIT_FORMAT_VERSION
            )));
        }
        Ok(parsed.entries)
    }

    /// Atomically writes `entries` to the backing file, creating parent dirs.
    fn write(&self, entries: Vec<AuditEntry>) -> Result<(), NodError> {
        let document = AuditFile {
            version: AUDIT_FORMAT_VERSION,
            entries,
        };
        let raw = serde_json::to_vec_pretty(&document)
            .map_err(|e| NodError::config(format!("cannot serialise history: {}", e)))?;

        write_atomic_shared(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write history {}: {}",
                self.path.display(),
                error
            ))
        })
    }

    /// Appends one entry under the store's cross-process lock.
    fn append(&self, entry: AuditEntry) -> Result<(), NodError> {
        let lock_path = self.lock_path();
        let lock = open_shared_lock(&lock_path).map_err(|error| {
            NodError::config(format!(
                "cannot open history lock {}: {}",
                lock_path.display(),
                error
            ))
        })?;
        let result = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            return Err(NodError::config(format!(
                "cannot lock history {}: {}",
                lock_path.display(),
                error
            )));
        }
        let mut all = self.read()?;
        all.push(entry);
        self.write(all)
    }
}

impl Default for JsonAuditStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AuditStorePort for JsonAuditStore {
    fn location(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }

    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.append(entry)
    }

    async fn entries(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        let mut all = self.read()?;

        if let Some(host_filter) = &host {
            all.retain(|e| &e.host == host_filter);
        }

        // Newest-first (the file is append-ordered oldest-first).
        all.reverse();

        if let Some(limit) = limit {
            all.truncate(limit);
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::audit::AuditOperation;
    use crate::domain::time::from_unix_secs;
    use std::collections::BTreeSet;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::tempdir;

    fn entry(host: &str, outcome: &str, secs: u64) -> AuditEntry {
        AuditEntry::at(from_unix_secs(secs), host, AuditOperation::Deploy, outcome)
    }

    #[tokio::test]
    async fn missing_file_reads_as_empty_not_an_error() {
        let dir = tempdir().unwrap();
        let store = JsonAuditStore::at(dir.path().join("history.json"));
        let entries = store.entries(None, None).await.unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn recorded_entries_round_trip_and_sort_newest_first() {
        let dir = tempdir().unwrap();
        let store = JsonAuditStore::at(dir.path().join("history.json"));
        store.record(entry("jello", "completed", 1)).await.unwrap();
        store.record(entry("atlas", "failed", 2)).await.unwrap();
        store
            .record(entry("jello", "rolled_back", 3))
            .await
            .unwrap();

        let all = store.entries(None, None).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].host, "jello");
        assert_eq!(all[0].outcome, "rolled_back");
        assert_eq!(all[2].host, "jello");
        assert_eq!(all[2].outcome, "completed");
    }

    #[tokio::test]
    async fn file_is_versioned_and_atomic_format() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        let store = JsonAuditStore::at(path.clone());
        store.record(entry("jello", "completed", 1)).await.unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["version"], 4);
        assert_eq!(value["entries"].as_array().unwrap().len(), 1);
        let dir_meta = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o770);
        let file_meta = std::fs::metadata(&path).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(file_meta.gid(), dir_meta.gid());
        let lock_meta = std::fs::metadata(store.lock_path()).unwrap();
        assert_eq!(lock_meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(lock_meta.gid(), dir_meta.gid());
    }

    #[test]
    fn concurrent_appends_preserve_every_entry() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(JsonAuditStore::at(dir.path().join("history.json")));
        let mut handles = Vec::new();
        for index in 0..16 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store.append(entry(
                    &format!("host{index}"),
                    "completed",
                    index as u64 + 1,
                ))
            }));
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        let all = store.read().unwrap();
        assert_eq!(all.len(), 16);
        let hosts: BTreeSet<&str> = all.iter().map(|item| item.host.as_str()).collect();
        assert_eq!(hosts.len(), 16);
    }

    #[test]
    fn location_reports_the_backing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        let store = JsonAuditStore::at(path.clone());

        assert_eq!(store.location(), Some(path));
    }

    #[test]
    fn from_env_prefers_the_configured_path() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("audit.json");

        std::env::set_var("NOD_AUDIT_PATH", &path);
        let store = JsonAuditStore::from_env();
        std::env::remove_var("NOD_AUDIT_PATH");

        assert_eq!(store.location(), Some(path));
    }

    #[tokio::test]
    async fn entries_narrow_by_host_filter() {
        let dir = tempdir().unwrap();
        let store = JsonAuditStore::at(dir.path().join("history.json"));
        store.record(entry("jello", "completed", 1)).await.unwrap();
        store.record(entry("atlas", "completed", 2)).await.unwrap();

        let jello = store
            .entries(Some("jello".to_string()), None)
            .await
            .unwrap();
        assert_eq!(jello.len(), 1);
        assert_eq!(jello[0].host, "jello");
    }

    #[tokio::test]
    async fn record_propagates_a_write_failure() {
        let dir = tempdir().unwrap();
        let blocker = dir.path().join("not_a_dir");
        std::fs::write(&blocker, "x").unwrap();
        let store = JsonAuditStore::at(blocker.join("history.json"));
        let err = store
            .record(entry("jello", "completed", 1))
            .await
            .unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
    }

    #[tokio::test]
    async fn record_propagates_corrupt_history_instead_of_truncating() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        std::fs::write(&path, "not valid json {").unwrap();
        let store = JsonAuditStore::at(path.clone());
        let err = store
            .record(entry("jello", "completed", 1))
            .await
            .unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("not valid json"));
    }

    #[tokio::test]
    async fn version_three_and_two_documents_remain_readable() {
        let dir = tempdir().unwrap();
        for version in [4u32, 3, 2] {
            let path = dir.path().join(format!("history-v{version}.json"));
            std::fs::write(
                &path,
                format!(
                    r#"{{"version":{version},"entries":[{{"at":"2023-11-14T22:13:20Z","host":"atlas","operation":"deploy","outcome":"completed","actor":{{"uid":1000,"user":"alice","groups":["ops"],"agent":"ci"}}}}]}}"#
                ),
            )
            .unwrap();
            let store = JsonAuditStore::at(path);
            let entries = store.entries(None, None).await.unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(
                entries[0]
                    .actor
                    .as_ref()
                    .and_then(|actor| actor.agent.as_deref()),
                Some("ci")
            );
        }
    }

    #[tokio::test]
    async fn unsupported_version_is_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        std::fs::write(&path, r#"{"version":1,"entries":[]}"#).unwrap();
        let store = JsonAuditStore::at(path);
        let err = store.entries(None, None).await.unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
        assert!(err.to_string().contains("version"));
    }

    #[tokio::test]
    async fn limit_caps_the_newest_entries() {
        let dir = tempdir().unwrap();
        let store = JsonAuditStore::at(dir.path().join("history.json"));
        store.record(entry("a", "ok", 1)).await.unwrap();
        store.record(entry("b", "ok", 2)).await.unwrap();
        store.record(entry("c", "ok", 3)).await.unwrap();

        let capped = store.entries(None, Some(2)).await.unwrap();
        assert_eq!(capped.len(), 2);
        assert_eq!(capped[0].host, "c");
        assert_eq!(capped[1].host, "b");
    }
}
