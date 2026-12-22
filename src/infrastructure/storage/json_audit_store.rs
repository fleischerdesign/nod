//! JSON audit store adapter (v3).
//!
//! The file is a versioned document `{"version":3,"entries":[...]}` written
//! atomically (temp file + rename) with mode 0644. `record` appends an
//! already-built entry; `entries` reads newest-first with optional host filter
//! and count cap. A missing file reads as an empty history; a corrupt or
//! unsupported document is a configuration error and is never overwritten.

use async_trait::async_trait;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::domain::audit::AuditEntry;
use crate::domain::errors::NodError;
use crate::domain::ports::audit_store::AuditStorePort;

/// On-disk audit history format version.
pub const AUDIT_FORMAT_VERSION: u32 = 3;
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
        if parsed.version != AUDIT_FORMAT_VERSION && parsed.version != AUDIT_FORMAT_VERSION_V2 {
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
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| {
            NodError::config(format!(
                "cannot create history dir {}: {}",
                parent.display(),
                e
            ))
        })?;

        let document = AuditFile {
            version: AUDIT_FORMAT_VERSION,
            entries,
        };
        let raw = serde_json::to_vec_pretty(&document)
            .map_err(|e| NodError::config(format!("cannot serialise history: {}", e)))?;

        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("history.json");
        let temp_path = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));

        if let Err(error) = std::fs::write(&temp_path, &raw) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(NodError::config(format!(
                "cannot write history {}: {}",
                self.path.display(),
                error
            )));
        }
        // The history holds host names, outcomes and timestamps - no secrets -
        // and an operator must be able to read it while the reconciler writes
        // as its service account.
        if let Err(error) =
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o644))
        {
            let _ = std::fs::remove_file(&temp_path);
            return Err(NodError::config(format!(
                "cannot make history readable {}: {}",
                self.path.display(),
                error
            )));
        }
        if let Err(error) = std::fs::rename(&temp_path, &self.path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(NodError::config(format!(
                "cannot replace history {}: {}",
                self.path.display(),
                error
            )));
        }
        Ok(())
    }

    /// Appends one entry.
    fn append(&self, entry: AuditEntry) -> Result<(), NodError> {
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
        assert_eq!(value["version"], 3);
        assert_eq!(value["entries"].as_array().unwrap().len(), 1);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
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
