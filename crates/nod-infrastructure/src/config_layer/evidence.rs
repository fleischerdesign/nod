//! Git-common-dir evidence cache adapter for CFG-4a (spec §19 B9).
//!
//! Evidence records live under `<git-common-dir>/nod-config/evidence/` with
//! directory mode 0700, file mode 0600 and atomic temp/fsync/rename writes.
//! They are a cache, not desired state, and the newest 64 records are kept.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::process::Command;

use nod_domain::config_gate::{GateRecord, GATE_SCHEMA_VERSION};
use nod_domain::config_workspace::{EvidenceRecord, EVIDENCE_SCHEMA_VERSION};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::EvidenceStorePort;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_EVIDENCE_RECORDS: usize = 64;
const MAX_GATE_RECORDS: usize = 64;

/// File-backed evidence cache bound to a repository's Git common directory.
pub struct GitEvidenceStore {
    git_binary: String,
}

impl Default for GitEvidenceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GitEvidenceStore {
    /// Builds the adapter using the `git` executable.
    pub fn new() -> Self {
        Self {
            git_binary: "git".to_string(),
        }
    }

    /// Overrides the git executable (tests).
    pub fn with_git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self
    }

    async fn git_output(
        &self,
        repo: &Path,
        args: &[&str],
    ) -> Result<std::process::Output, NodError> {
        let mut command = Command::new(&self.git_binary);
        command
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0");
        command.output().await.map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot run git: {error}"),
            )
        })
    }

    async fn common_dir(&self, repo: &Path) -> Result<PathBuf, NodError> {
        let output = self
            .git_output(repo, &["rev-parse", "--is-inside-work-tree"])
            .await?;
        if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != "true" {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("`{}` is not a Git working tree", repo.display()),
            ));
        }
        let common = self
            .git_output(repo, &["rev-parse", "--git-common-dir"])
            .await?;
        if !common.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "cannot resolve the git common directory",
            ));
        }
        let text = String::from_utf8_lossy(&common.stdout).trim().to_string();
        if text.is_empty() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "git common directory is empty",
            ));
        }
        let path = PathBuf::from(&text);
        let common_dir = if path.is_absolute() {
            path
        } else {
            repo.join(path)
        };
        Ok(common_dir)
    }

    async fn subdir(&self, repo: &Path, name: &str) -> Result<PathBuf, NodError> {
        Ok(self.common_dir(repo).await?.join("nod-config").join(name))
    }

    async fn evidence_dir(&self, repo: &Path) -> Result<PathBuf, NodError> {
        self.subdir(repo, "evidence").await
    }

    async fn gates_dir(&self, repo: &Path) -> Result<PathBuf, NodError> {
        self.subdir(repo, "gates").await
    }

    fn validate_digest(digest: &str) -> Result<(), NodError> {
        let valid = !digest.is_empty()
            && digest.len() <= 128
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !valid {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "evidence digest must be lowercase hexadecimal",
            ));
        }
        Ok(())
    }

    fn record_path(dir: &Path, digest: &str) -> PathBuf {
        dir.join(format!("{digest}.json"))
    }

    fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        if parent
            .parent()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            == Some("nod-config")
        {
            if let Some(config_dir) = parent.parent() {
                std::fs::set_permissions(config_dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            if metadata.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to replace a symlink evidence record",
                ));
            }
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("evidence");
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(".{file_name}.nod-tmp-{}-{counter}", std::process::id());
        let temp_path = parent.join(temp_name);
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&temp_path, path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        result
    }

    fn serialize(record: &EvidenceRecord) -> Result<Vec<u8>, NodError> {
        let mut bytes = serde_json::to_vec_pretty(record).map_err(|error| {
            NodError::config_layer(
                "config.write_failed",
                format!("cannot serialize evidence record: {error}"),
            )
        })?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn parse_record(raw: &[u8], name: &str) -> Result<EvidenceRecord, NodError> {
        let record: EvidenceRecord = serde_json::from_slice(raw).map_err(|error| {
            NodError::config_layer(
                "config.intent_invalid",
                format!("evidence record `{name}` is invalid: {error}"),
            )
        })?;
        if record.schema_version != EVIDENCE_SCHEMA_VERSION {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                format!(
                    "evidence record `{name}` has unsupported schema_version {}",
                    record.schema_version
                ),
            ));
        }
        Ok(record)
    }

    fn prune_records(dir: &Path, limit: usize, label: &str) -> Result<(), NodError> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(NodError::config_layer(
                    "config.write_failed",
                    format!("cannot read {label} directory: {error}"),
                ))
            }
        };
        let mut files: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
            files.push((modified, name, entry.path()));
        }
        if files.len() <= limit {
            return Ok(());
        }
        files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        let remove_count = files.len() - limit;
        for (_, _, path) in files.into_iter().take(remove_count) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::config_layer(
                        "config.write_failed",
                        format!("cannot prune {label}: {error}"),
                    ))
                }
            }
        }
        Ok(())
    }

    fn prune(dir: &Path) -> Result<(), NodError> {
        Self::prune_records(dir, MAX_EVIDENCE_RECORDS, "evidence record")
    }

    fn parse_gate_record(raw: &[u8], name: &str) -> Result<GateRecord, NodError> {
        let record: GateRecord = serde_json::from_slice(raw).map_err(|error| {
            NodError::config_layer(
                "config.intent_invalid",
                format!("gate record `{name}` is invalid: {error}"),
            )
        })?;
        if record.schema_version != GATE_SCHEMA_VERSION {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                format!(
                    "gate record `{name}` has unsupported schema_version {}",
                    record.schema_version
                ),
            ));
        }
        if !record.verify_digest() {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                format!("gate record `{name}` digest does not match its content"),
            ));
        }
        Ok(record)
    }
}

#[async_trait]
impl EvidenceStorePort for GitEvidenceStore {
    async fn put(&self, repo: &Path, record: &EvidenceRecord) -> Result<(), NodError> {
        if record.schema_version != EVIDENCE_SCHEMA_VERSION {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "evidence record schema_version must be 1",
            ));
        }
        Self::validate_digest(&record.proposal_digest)?;
        let dir = self.evidence_dir(repo).await?;
        let path = Self::record_path(&dir, &record.proposal_digest);
        let bytes = Self::serialize(record)?;
        Self::atomic_write(&path, &bytes).map_err(|error| {
            NodError::config_layer(
                "config.write_failed",
                format!("cannot write evidence record: {error}"),
            )
        })?;
        Self::prune(&dir)?;
        Ok(())
    }

    async fn get(&self, repo: &Path, digest: &str) -> Result<Option<EvidenceRecord>, NodError> {
        Self::validate_digest(digest)?;
        let dir = self.evidence_dir(repo).await?;
        let path = Self::record_path(&dir, digest);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(Self::parse_record(&bytes, digest)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot read evidence record: {error}"),
            )),
        }
    }

    async fn remove(&self, repo: &Path, digest: &str) -> Result<(), NodError> {
        Self::validate_digest(digest)?;
        let dir = self.evidence_dir(repo).await?;
        let path = Self::record_path(&dir, digest);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(NodError::config_layer(
                "config.write_failed",
                format!("cannot remove evidence record: {error}"),
            )),
        }
    }

    async fn latest(&self, repo: &Path) -> Result<Option<EvidenceRecord>, NodError> {
        let dir = self.evidence_dir(repo).await?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::config_layer(
                    "config.repository_unsupported",
                    format!("cannot read evidence directory: {error}"),
                ))
            }
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else {
                continue;
            };
            if let Ok(record) = Self::parse_record(&bytes, &name) {
                records.push(record);
            }
        }
        records.sort_by(|left, right| {
            right
                .created
                .cmp(&left.created)
                .then_with(|| right.proposal_digest.cmp(&left.proposal_digest))
        });
        Ok(records.into_iter().next())
    }

    async fn put_gate(&self, repo: &Path, record: &GateRecord) -> Result<(), NodError> {
        if record.schema_version != GATE_SCHEMA_VERSION {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "gate record schema_version must be 1",
            ));
        }
        Self::validate_digest(&record.gate_digest)?;
        if record.gate_digest.len() != 64 {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "gate digest must be 64 lowercase hex characters",
            ));
        }
        if !record.verify_digest() {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "gate record digest does not match its content",
            ));
        }
        let dir = self.gates_dir(repo).await?;
        let path = Self::record_path(&dir, &record.gate_digest);
        let mut bytes = serde_json::to_vec_pretty(record).map_err(|error| {
            NodError::config_layer(
                "config.write_failed",
                format!("cannot serialize gate record: {error}"),
            )
        })?;
        bytes.push(b'\n');
        Self::atomic_write(&path, &bytes).map_err(|error| {
            NodError::config_layer(
                "config.write_failed",
                format!("cannot write gate record: {error}"),
            )
        })?;
        Self::prune_records(&dir, MAX_GATE_RECORDS, "gate record")?;
        Ok(())
    }

    async fn get_gate(&self, repo: &Path, digest: &str) -> Result<Option<GateRecord>, NodError> {
        Self::validate_digest(digest)?;
        let dir = self.gates_dir(repo).await?;
        let path = Self::record_path(&dir, digest);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let record = Self::parse_gate_record(&bytes, digest)?;
                if record.gate_digest != digest {
                    return Err(NodError::config_layer(
                        "config.intent_invalid",
                        "gate record digest does not match its file name",
                    ));
                }
                Ok(Some(record))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot read gate record: {error}"),
            )),
        }
    }

    async fn list_gates(&self, repo: &Path) -> Result<Vec<GateRecord>, NodError> {
        let dir = self.gates_dir(repo).await?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(NodError::config_layer(
                    "config.repository_unsupported",
                    format!("cannot read gates directory: {error}"),
                ))
            }
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else {
                continue;
            };
            if let Ok(record) = Self::parse_gate_record(&bytes, &name) {
                records.push(record);
            }
        }
        records.sort_by(|left, right| {
            right
                .created
                .cmp(&left.created)
                .then_with(|| right.gate_digest.cmp(&left.gate_digest))
        });
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_gate::{GateAccepts, GateSystemRecord};
    use nod_domain::config_intent::{ClosureAttribution, GateDecision};
    use nod_domain::time::now;

    fn git(repo: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn init_repo(dir: &Path) {
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join("README.md"), "repo\n").unwrap();
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-qm", "init"]);
    }

    fn record(digest: &str) -> EvidenceRecord {
        EvidenceRecord {
            schema_version: 1,
            proposal_digest: digest.to_string(),
            operation: "propose".into(),
            reason: "test reason".into(),
            head_commit: "0".repeat(40),
            proven_tree: "1".repeat(40),
            touched_paths: vec!["nod/intents/set-a.json".into()],
            intent_set_digest: "set".into(),
            loader_digest: "loader".into(),
            lock_digest: "lock".into(),
            environment_digest: "env".into(),
            gate: GateDecision {
                required: vec!["schema_syntax".into()],
                satisfied: true,
                blocking: Vec::new(),
            },
            reverts: Vec::new(),
            actor: "user:test".into(),
            created: now(),
            patch_digest: None,
        }
    }

    #[tokio::test]
    async fn evidence_record_permissions_atomicity_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let store = GitEvidenceStore::new();
        let digest = "a".repeat(64);
        assert!(store.get(repo, &digest).await.unwrap().is_none());
        store.put(repo, &record(&digest)).await.unwrap();
        let evidence_dir = repo.join(".git/nod-config/evidence");
        let dir_mode = std::fs::metadata(&evidence_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file = evidence_dir.join(format!("{digest}.json"));
        let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        let loaded = store.get(repo, &digest).await.unwrap().unwrap();
        assert_eq!(loaded.proposal_digest, digest);
        assert_eq!(loaded.reason, "test reason");
        // No temp files remain.
        let leftovers: Vec<_> = std::fs::read_dir(&evidence_dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty());
        // Invalid digest is refused, missing is None.
        assert!(matches!(
            store.get(repo, "../escape").await,
            Err(NodError::ConfigLayer { ref code, .. }) if code == "config.intent_invalid"
        ));
        assert!(store.get(repo, &"b".repeat(64)).await.unwrap().is_none());
        store.remove(repo, &digest).await.unwrap();
        assert!(store.get(repo, &digest).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn evidence_prunes_to_newest_64_and_latest_returns_newest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let store = GitEvidenceStore::new();
        let mut created = std::time::SystemTime::UNIX_EPOCH;
        for index in 0..66u32 {
            let digest = format!("{index:064x}");
            let mut rec = record(&digest);
            // Keep timestamps distinct and ascending.
            created += std::time::Duration::from_secs(1);
            rec.created = chrono::DateTime::<chrono::Utc>::from(created);
            store.put(repo, &rec).await.unwrap();
            // Filesystem mtime ordering is not guaranteed sub-second; stamp
            // file mtimes explicitly to make pruning deterministic.
            let path = repo
                .join(".git/nod-config/evidence")
                .join(format!("{digest}.json"));
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(created).unwrap();
        }
        let files: Vec<_> = std::fs::read_dir(repo.join(".git/nod-config/evidence"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
            .collect();
        assert_eq!(files.len(), 64);
        let latest = store.latest(repo).await.unwrap().unwrap();
        assert_eq!(latest.proposal_digest, format!("{:064x}", 65u32));
    }

    fn gate_record(seed: u32) -> GateRecord {
        GateRecord {
            schema_version: GATE_SCHEMA_VERSION,
            base_commit: format!("{seed:040x}"),
            base_tree: "tree-base".into(),
            revision_commit: format!("{:040x}", seed + 1),
            revision_tree: "tree-revision".into(),
            loader_version: Some("2".into()),
            loader_digest: Some("loader".into()),
            lock_digest: "lock".into(),
            environment_digest: "env".into(),
            intent_set_digest: format!("set-{seed}"),
            changed_ids: vec!["set-opt".into()],
            in_scope_systems: vec!["alpha".into()],
            systems: vec![GateSystemRecord {
                system: "alpha".into(),
                drv_path: Some(format!("/nix/store/{seed:032}-alpha.drv")),
                in_scope: true,
                attribution: ClosureAttribution::Unchanged,
            }],
            accepts: GateAccepts::default(),
            decision: GateDecision {
                required: vec!["schema_syntax".into()],
                satisfied: true,
                blocking: Vec::new(),
            },
            created: now(),
            actor: "user:test".into(),
            gate_digest: String::new(),
        }
        .stamped()
    }

    #[tokio::test]
    async fn gate_store_permissions_roundtrip_determinism_and_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let store = GitEvidenceStore::new();
        let record = gate_record(1);
        assert_eq!(record.gate_digest.len(), 64);
        assert_eq!(record.gate_digest, record.compute_gate_digest());
        // Digest excludes created/actor.
        let mut copy = record.clone();
        copy.created = now();
        copy.actor = "user:other".into();
        assert_eq!(record.gate_digest, copy.compute_gate_digest());

        assert!(store
            .get_gate(repo, &record.gate_digest)
            .await
            .unwrap()
            .is_none());
        store.put_gate(repo, &record).await.unwrap();
        let gates_dir = repo.join(".git/nod-config/gates");
        let dir_mode = std::fs::metadata(&gates_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let path = gates_dir.join(format!("{}.json", record.gate_digest));
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        let leftovers: Vec<_> = std::fs::read_dir(&gates_dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty());
        let loaded = store
            .get_gate(repo, &record.gate_digest)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded, record);
        assert_eq!(store.list_gates(repo).await.unwrap().len(), 1);
        assert_eq!(
            store.latest_gate(repo).await.unwrap().unwrap().gate_digest,
            record.gate_digest
        );
        // Tampering with the record fails digest validation on put.
        let mut tampered = record.clone();
        tampered.base_tree = "tampered".into();
        assert!(matches!(
            store.put_gate(repo, &tampered).await,
            Err(NodError::ConfigLayer { ref code, .. }) if code == "config.intent_invalid"
        ));
        // Tampering with the stored file fails get.
        let mut bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        bytes = text.replacen("tree-base", "tree-evil", 1).into_bytes();
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(
            store.get_gate(repo, &record.gate_digest).await,
            Err(NodError::ConfigLayer { ref code, .. }) if code == "config.intent_invalid"
        ));
        assert!(matches!(
            store.get_gate(repo, "../escape").await,
            Err(NodError::ConfigLayer { ref code, .. }) if code == "config.intent_invalid"
        ));
    }

    #[tokio::test]
    async fn gate_store_prunes_to_newest_64_and_latest_is_newest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let store = GitEvidenceStore::new();
        let mut created = std::time::SystemTime::UNIX_EPOCH;
        let mut last_digest = String::new();
        for index in 0..66u32 {
            let mut rec = gate_record(index);
            created += std::time::Duration::from_secs(1);
            rec.created = chrono::DateTime::<chrono::Utc>::from(created);
            last_digest = rec.gate_digest.clone();
            store.put_gate(repo, &rec).await.unwrap();
            let path = repo
                .join(".git/nod-config/gates")
                .join(format!("{}.json", rec.gate_digest));
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(created).unwrap();
        }
        let files: Vec<_> = std::fs::read_dir(repo.join(".git/nod-config/gates"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
            .collect();
        assert_eq!(files.len(), 64);
        let latest = store.latest_gate(repo).await.unwrap().unwrap();
        assert_eq!(latest.gate_digest, last_digest);
        assert_eq!(latest.base_commit, format!("{:040x}", 65u32));
    }
}
