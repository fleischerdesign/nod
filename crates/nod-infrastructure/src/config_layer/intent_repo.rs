//! Git working-tree intent repository adapter for CFG-3 (spec §18 A13).
//!
//! Writes atomic intent files into the working tree, stages exactly the
//! touched paths, records byte/index receipts for exact restore and guards
//! concurrent edits with a Git common-directory flock and status fingerprint.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::process::Command;

use nod_domain::config_intent::{
    canonical_bytes, FileAction, IndexEntry, IntentDocument, IntentId, IntentSet, IntentWrite,
    RestoreFailure, RestoreReport, WriteReceipt, WriteReceiptEntry,
};
use nod_domain::config_layer::SourceState;
use nod_domain::config_workspace::{
    CommitIntentDiff, CommitReceipt, CommitSpec, CommitTarget, HeadRef, RevInfo, WorkspaceWrite,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::{IntentLockGuard, IntentRepoPort};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Git-backed intent repository adapter bound to one configured intents dir.
pub struct GitIntentRepo {
    intents_dir: String,
    git_binary: String,
}

/// File-based flock guard; dropping closes the descriptor and releases the lock.
pub struct FileIntentLock {
    _file: File,
}

impl IntentLockGuard for FileIntentLock {}

impl GitIntentRepo {
    /// Builds the adapter for the configured relative intents directory.
    pub fn new(intents_dir: impl Into<String>) -> Self {
        Self {
            intents_dir: intents_dir.into(),
            git_binary: "git".to_string(),
        }
    }

    /// Overrides the git executable (tests).
    pub fn with_git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self
    }

    fn intents_dir(&self) -> String {
        self.intents_dir.trim_matches('/').to_string()
    }

    fn intent_relative_path(&self, id: &IntentId) -> String {
        format!("{}/{}", self.intents_dir(), id.file_name())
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

    async fn git_success(
        &self,
        repo: &Path,
        args: &[&str],
    ) -> Result<std::process::Output, NodError> {
        let output = self.git_output(repo, args).await?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("git {} failed: {detail}", args.join(" ")),
            ));
        }
        Ok(output)
    }

    async fn ensure_git_repo(&self, repo: &Path) -> Result<(), NodError> {
        let output = self
            .git_output(repo, &["rev-parse", "--is-inside-work-tree"])
            .await?;
        if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != "true" {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("`{}` is not a Git working tree", repo.display()),
            ));
        }
        self.ensure_repo_root(repo).await
    }

    async fn ensure_repo_root(&self, repo: &Path) -> Result<(), NodError> {
        let output = self
            .git_output(repo, &["rev-parse", "--show-toplevel"])
            .await?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!(
                    "cannot resolve the git toplevel for `{}`: {}",
                    repo.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        let top = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let repo_canonical = std::fs::canonicalize(repo).map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve repository `{}`: {error}", repo.display()),
            )
        })?;
        let top_canonical = std::fs::canonicalize(&top).map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve git toplevel `{top}`: {error}"),
            )
        })?;
        if repo_canonical != top_canonical {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!(
                    "flake root `{}` must equal the git toplevel `{}`",
                    repo_canonical.display(),
                    top_canonical.display()
                ),
            ));
        }
        Ok(())
    }

    async fn git_with_stdin(
        &self,
        repo: &Path,
        args: &[String],
        stdin: &[u8],
    ) -> Result<std::process::Output, NodError> {
        use tokio::io::AsyncWriteExt;
        let mut command = Command::new(&self.git_binary);
        command
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot run git: {error}"),
            )
        })?;
        if let Some(mut handle) = child.stdin.take() {
            handle.write_all(stdin).await.map_err(|error| {
                NodError::config_layer(
                    "config.commit_failed",
                    format!("cannot write git stdin: {error}"),
                )
            })?;
            let _ = handle.shutdown().await;
        }
        child.wait_with_output().await.map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot wait for git: {error}"),
            )
        })
    }

    async fn read_intent_set_at(&self, repo: &Path, rev: &str) -> Result<IntentSet, NodError> {
        let output = self
            .git_output(repo, &["ls-tree", "-r", "-z", rev, "--", "nod/intents"])
            .await?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                format!(
                    "cannot list intents at revision `{rev}`: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        let records: Vec<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .collect();
        let mut set = IntentSet::new();
        for record in records {
            let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                return Err(NodError::config_layer(
                    "config.invalid_result",
                    "unexpected git ls-tree record for intents",
                ));
            };
            let (meta, path) = (&record[..tab], &record[tab + 1..]);
            let path_text = String::from_utf8_lossy(path).to_string();
            let meta_fields: Vec<&str> = std::str::from_utf8(meta)
                .unwrap_or("")
                .split_whitespace()
                .collect();
            if meta_fields.len() != 3 || meta_fields[1] != "blob" {
                continue;
            }
            if path_text == "nod/intents/.gitkeep" {
                continue;
            }
            let Some(file) = path_text.strip_prefix("nod/intents/") else {
                continue;
            };
            let Some(stem) = file.strip_suffix(".json") else {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("unsupported entry `{path_text}` in intents directory"),
                ));
            };
            let id = IntentId::parse(stem).map_err(|_| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("invalid intent file name `{path_text}`"),
                )
            })?;
            let blob = self
                .git_output(repo, &["cat-file", "blob", meta_fields[2]])
                .await?;
            if !blob.status.success() {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("cannot read intent blob `{path_text}`"),
                ));
            }
            let raw = String::from_utf8(blob.stdout).map_err(|_| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("intent `{path_text}` is not valid UTF-8"),
                )
            })?;
            let document = IntentDocument::from_json_str(&raw).map_err(|error| {
                let detail = match error {
                    NodError::ConfigLayer { detail, .. } => detail,
                    other => other.to_string(),
                };
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("intent `{path_text}`: {detail}"),
                )
            })?;
            if document.id != id {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("intent `{path_text}` id must equal the file stem `{id}`"),
                ));
            }
            set.set_document(document);
        }
        Ok(set)
    }

    async fn common_dir(&self, repo: &Path) -> Result<PathBuf, NodError> {
        self.ensure_git_repo(repo).await?;
        let output = self
            .git_success(repo, &["rev-parse", "--git-common-dir"])
            .await?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if text.is_empty() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "git common directory is empty",
            ));
        }
        let path = PathBuf::from(&text);
        Ok(if path.is_absolute() {
            path
        } else {
            repo.join(path)
        })
    }

    fn validate_relative(path: &str) -> Result<PathBuf, NodError> {
        if path.is_empty() || path.starts_with('/') {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("intent path `{path}` must be repository-relative"),
            ));
        }
        let mut cleaned = PathBuf::new();
        for component in Path::new(path).components() {
            match component {
                Component::Normal(part) => cleaned.push(part),
                _ => {
                    return Err(NodError::config_layer(
                        "config.repository_unsupported",
                        format!("intent path `{path}` escapes the repository"),
                    ))
                }
            }
        }
        if cleaned.as_os_str().is_empty() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "intent path is empty",
            ));
        }
        Ok(cleaned)
    }

    fn ensure_inside_repo(repo: &Path, relative: &Path) -> Result<PathBuf, NodError> {
        let repo_canonical = std::fs::canonicalize(repo).map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve repository `{}`: {error}", repo.display()),
            )
        })?;
        let target = repo_canonical.join(relative);
        // Reject existing symlinks anywhere at the leaf.
        if let Ok(metadata) = std::fs::symlink_metadata(&target) {
            if metadata.file_type().is_symlink() {
                return Err(NodError::config_layer(
                    "config.repository_unsupported",
                    format!("refusing to write through symlink `{}`", relative.display()),
                ));
            }
        }
        // Canonicalize the nearest existing ancestor and require it inside repo.
        let mut ancestor = target.parent().map(Path::to_path_buf);
        while let Some(candidate) = ancestor {
            if candidate.exists() {
                let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
                    NodError::config_layer(
                        "config.repository_unsupported",
                        format!(
                            "cannot resolve intent parent `{}`: {error}",
                            candidate.display()
                        ),
                    )
                })?;
                if !canonical.starts_with(&repo_canonical) {
                    return Err(NodError::config_layer(
                        "config.repository_unsupported",
                        format!(
                            "intent path `{}` escapes the repository through a symlink",
                            relative.display()
                        ),
                    ));
                }
                return Ok(target);
            }
            ancestor = candidate.parent().map(Path::to_path_buf);
        }
        Ok(target)
    }

    async fn index_entry(
        &self,
        repo: &Path,
        relative: &str,
    ) -> Result<Option<IndexEntry>, NodError> {
        let output = self
            .git_success(repo, &["ls-files", "--stage", "-z", "--", relative])
            .await?;
        let stdout = output.stdout;
        let records: Vec<&[u8]> = stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .collect();
        if records.is_empty() {
            return Ok(None);
        }
        if records.len() > 1 {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("index has unmerged entries for `{relative}`"),
            ));
        }
        let record = String::from_utf8_lossy(records[0]).to_string();
        let Some((meta, _path)) = record.split_once('\t') else {
            return Err(NodError::config_layer(
                "config.invalid_result",
                format!("unexpected git ls-files output for `{relative}`"),
            ));
        };
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if fields.len() != 3 || fields[2] != "0" {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("index has unmerged or malformed entry for `{relative}`"),
            ));
        }
        Ok(Some(IndexEntry {
            mode: fields[0].to_string(),
            blob: fields[1].to_string(),
        }))
    }

    async fn capture_entry(
        &self,
        repo: &Path,
        relative: &str,
        action: nod_domain::config_intent::FileAction,
    ) -> Result<WriteReceiptEntry, NodError> {
        let target = Self::ensure_inside_repo(repo, Path::new(relative))?;
        let (previous_bytes, previous_mode) = match std::fs::symlink_metadata(&target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(NodError::config_layer(
                        "config.repository_unsupported",
                        format!("refusing to write through symlink `{relative}`"),
                    ));
                }
                if metadata.is_dir() {
                    return Err(NodError::config_layer(
                        "config.write_failed",
                        format!("intent path `{relative}` is a directory"),
                    ));
                }
                if !metadata.is_file() {
                    return Err(NodError::config_layer(
                        "config.write_failed",
                        format!("intent path `{relative}` is not a regular file"),
                    ));
                }
                let bytes = std::fs::read(&target).map_err(|error| {
                    NodError::config_layer(
                        "config.write_failed",
                        format!("cannot read existing `{relative}`: {error}"),
                    )
                })?;
                let mode = metadata.permissions().mode() & 0o7777;
                (Some(bytes), Some(mode))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
            Err(error) => {
                return Err(NodError::config_layer(
                    "config.write_failed",
                    format!("cannot inspect `{relative}`: {error}"),
                ))
            }
        };
        let previous_index = self.index_entry(repo, relative).await?;
        Ok(WriteReceiptEntry {
            file: relative.to_string(),
            action,
            previous_bytes,
            previous_mode,
            previous_index,
        })
    }

    fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), std::io::Error> {
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            if metadata.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to replace a symlink",
                ));
            }
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("intent");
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
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode))?;
            if let Ok(metadata) = std::fs::symlink_metadata(path) {
                if metadata.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to replace a symlink",
                    ));
                }
            }
            std::fs::rename(&temp_path, path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        result
    }

    async fn restore_entries(&self, repo: &Path, entries: &[WriteReceiptEntry]) -> RestoreReport {
        let mut restored = Vec::new();
        let mut failures = Vec::new();
        for entry in entries {
            let target = match Self::validate_relative(&entry.file) {
                Ok(relative) => repo.join(relative),
                Err(error) => {
                    failures.push(RestoreFailure {
                        file: entry.file.clone(),
                        blob: entry
                            .previous_index
                            .as_ref()
                            .map(|index| index.blob.clone()),
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            let mut failed = false;
            let worktree_result = match &entry.previous_bytes {
                Some(bytes) => {
                    let mode = entry.previous_mode.unwrap_or(0o644);
                    Self::atomic_write(&target, bytes, mode).map_err(|error| error.to_string())
                }
                None => match std::fs::remove_file(&target) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error.to_string()),
                },
            };
            if let Err(detail) = worktree_result {
                failed = true;
                failures.push(RestoreFailure {
                    file: entry.file.clone(),
                    blob: entry
                        .previous_index
                        .as_ref()
                        .map(|index| index.blob.clone()),
                    detail: format!("worktree restore failed: {detail}"),
                });
            }
            let index_result = match &entry.previous_index {
                Some(index) => {
                    let cacheinfo = format!("{},{},{}", index.mode, index.blob, entry.file);
                    let output = self
                        .git_output(repo, &["update-index", "--add", "--cacheinfo", &cacheinfo])
                        .await;
                    match output {
                        Ok(output) if output.status.success() => Ok(()),
                        Ok(output) => Err(format!(
                            "git update-index failed: {}",
                            String::from_utf8_lossy(&output.stderr).trim()
                        )),
                        Err(error) => Err(error.to_string()),
                    }
                }
                None => {
                    match self
                        .git_output(repo, &["ls-files", "--stage", "--", &entry.file])
                        .await
                    {
                        Ok(output) if output.status.success() && output.stdout.is_empty() => Ok(()),
                        Ok(output) if output.status.success() => {
                            let remove = self
                                .git_output(
                                    repo,
                                    &["update-index", "--force-remove", "--", &entry.file],
                                )
                                .await;
                            match remove {
                                Ok(remove) if remove.status.success() => Ok(()),
                                Ok(remove) => Err(format!(
                                    "git update-index --force-remove failed: {}",
                                    String::from_utf8_lossy(&remove.stderr).trim()
                                )),
                                Err(error) => Err(error.to_string()),
                            }
                        }
                        Ok(output) => Err(format!(
                            "git ls-files failed: {}",
                            String::from_utf8_lossy(&output.stderr).trim()
                        )),
                        Err(error) => Err(error.to_string()),
                    }
                }
            };
            if let Err(detail) = index_result {
                failed = true;
                failures.push(RestoreFailure {
                    file: entry.file.clone(),
                    blob: entry
                        .previous_index
                        .as_ref()
                        .map(|index| index.blob.clone()),
                    detail: format!("index restore failed: {detail}"),
                });
            }
            if !failed {
                restored.push(entry.file.clone());
            }
        }
        RestoreReport { restored, failures }
    }

    async fn restore_or_error(&self, repo: &Path, receipt: &WriteReceipt) -> Result<(), NodError> {
        let report = self.restore_entries(repo, &receipt.entries).await;
        if let Some(error) = report.into_failure_error() {
            return Err(error);
        }
        Ok(())
    }
}

#[async_trait]
impl IntentRepoPort for GitIntentRepo {
    async fn lock(
        &self,
        repo: &Path,
        timeout: Duration,
    ) -> Result<Box<dyn IntentLockGuard>, NodError> {
        let common = self.common_dir(repo).await?;
        let lock_path = common.join("nod-config.lock");
        let deadline = Instant::now() + timeout;
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(|error| {
                    NodError::config_layer(
                        "config.repository_unsupported",
                        format!("cannot open config lock `{}`: {error}", lock_path.display()),
                    )
                })?;
            let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Box::new(FileIntentLock { _file: file }));
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EAGAIN) {
                return Err(NodError::config_layer(
                    "config.workspace_locked",
                    format!("cannot lock config workspace: {error}"),
                ));
            }
            if Instant::now() >= deadline {
                return Err(NodError::config_layer(
                    "config.workspace_locked",
                    "config workspace is locked by another nod config operation",
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn read_intents(&self, source: &SourceState) -> Result<IntentSet, NodError> {
        let dir = source.snapshot.source_path.join(self.intents_dir());
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(IntentSet::new())
            }
            Err(error) => {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("cannot read intents directory `{}`: {error}", dir.display()),
                ))
            }
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("cannot read intents directory entry: {error}"),
                )
            })?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let file_type = entry.file_type().map_err(|error| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("cannot inspect intent entry `{name}`: {error}"),
                )
            })?;
            if !file_type.is_file() {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("unsupported entry `{name}` in intents directory"),
                ));
            }
            let Some(stem) = name.strip_suffix(".json") else {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("invalid intent file name `{name}`"),
                ));
            };
            let id = IntentId::parse(stem).map_err(|_| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("invalid intent file name `{name}`"),
                )
            })?;
            files.push((id, entry.path(), name));
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let mut set = IntentSet::new();
        for (id, path, name) in files {
            let raw = std::fs::read_to_string(&path).map_err(|error| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("cannot read intent `{name}`: {error}"),
                )
            })?;
            let document = IntentDocument::from_json_str(&raw).map_err(|error| {
                let detail = match error {
                    NodError::ConfigLayer { detail, .. } => detail,
                    other => other.to_string(),
                };
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("intent `{name}`: {detail}"),
                )
            })?;
            if document.id != id {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    format!("intent `{name}` id must equal the file stem `{id}`"),
                ));
            }
            set.set_document(document);
        }
        Ok(set)
    }

    async fn preflight(&self, repo: &Path, paths: &[String]) -> Result<(), NodError> {
        self.ensure_git_repo(repo).await?;
        for path in paths {
            let relative = Self::validate_relative(path)?;
            let relative_text = relative.to_string_lossy().replace('\\', "/");
            let _ = Self::ensure_inside_repo(repo, &relative)?;

            // Ignored target paths are refused before writing.
            let ignore = self
                .git_output(repo, &["check-ignore", "-q", "--", &relative_text])
                .await?;
            if ignore.status.success() {
                return Err(NodError::config_layer(
                    "config.intents_ignored",
                    format!("intent path `{relative_text}` is gitignored"),
                ));
            }
            if ignore.status.code() != Some(1) {
                return Err(NodError::config_layer(
                    "config.repository_unsupported",
                    format!(
                        "git check-ignore failed for `{relative_text}`: {}",
                        String::from_utf8_lossy(&ignore.stderr).trim()
                    ),
                ));
            }

            // Tracked paths must have no unstaged edits; an existing untracked
            // file at the target path is refused as an unstaged edit too.
            let tracked = self
                .git_output(repo, &["ls-files", "--error-unmatch", "--", &relative_text])
                .await?;
            if tracked.status.success() {
                let diff = self
                    .git_output(repo, &["diff", "--quiet", "--", &relative_text])
                    .await?;
                if diff.status.code() == Some(1) {
                    return Err(NodError::config_layer(
                        "config.intent_dirty",
                        format!("intent path `{relative_text}` has unstaged edits"),
                    ));
                }
                if diff.status.code() != Some(0) {
                    return Err(NodError::config_layer(
                        "config.repository_unsupported",
                        format!(
                            "git diff failed for `{relative_text}`: {}",
                            String::from_utf8_lossy(&diff.stderr).trim()
                        ),
                    ));
                }
            } else {
                let target = repo.join(&relative);
                match std::fs::symlink_metadata(&target) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(NodError::config_layer(
                            "config.repository_unsupported",
                            format!("refusing to write through symlink `{relative_text}`"),
                        ))
                    }
                    Ok(metadata) if metadata.is_file() => {
                        return Err(NodError::config_layer(
                            "config.intent_dirty",
                            format!(
                                "intent path `{relative_text}` has an untracked file; stage or remove it first"
                            ),
                        ))
                    }
                    Ok(metadata) if metadata.is_dir() => {
                        return Err(NodError::config_layer(
                            "config.write_failed",
                            format!("intent path `{relative_text}` is a directory"),
                        ))
                    }
                    Ok(_) => {
                        return Err(NodError::config_layer(
                            "config.repository_unsupported",
                            format!("intent path `{relative_text}` is not a regular file"),
                        ))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(NodError::config_layer(
                            "config.write_failed",
                            format!("cannot inspect `{relative_text}`: {error}"),
                        ))
                    }
                }
            }
        }
        Ok(())
    }

    async fn path_tracked(&self, repo: &Path, path: &str) -> Result<bool, NodError> {
        self.ensure_git_repo(repo).await?;
        let relative = Self::validate_relative(path)?;
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        let output = self
            .git_output(repo, &["ls-files", "--", &relative_text])
            .await?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!(
                    "git ls-files failed for `{relative_text}`: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }

    async fn path_tracked_regular_at_head(
        &self,
        repo: &Path,
        path: &str,
    ) -> Result<bool, NodError> {
        self.ensure_git_repo(repo).await?;
        let relative = Self::validate_relative(path)?;
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        let output = self
            .git_output(repo, &["ls-tree", "-z", "HEAD", "--", &relative_text])
            .await?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!(
                    "git ls-tree failed for `{relative_text}`: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        let records: Vec<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .collect();
        if records.len() != 1 {
            return Ok(false);
        }
        let record = String::from_utf8_lossy(records[0]);
        let Some((meta, found_path)) = record.split_once('\t') else {
            return Ok(false);
        };
        if found_path != relative_text {
            return Ok(false);
        }
        let fields: Vec<&str> = meta.split_whitespace().collect();
        Ok(fields.len() == 3
            && fields[1] == "blob"
            && (fields[0] == "100644" || fields[0] == "100755"))
    }

    async fn apply_patch(
        &self,
        repo: &Path,
        patch: &[u8],
        touched_paths: &[String],
    ) -> Result<WriteReceipt, NodError> {
        self.ensure_git_repo(repo).await?;
        if touched_paths.is_empty() {
            return Err(NodError::config_layer(
                "config.patch_invalid",
                "verified patch has no touched paths",
            ));
        }
        let mut entries = Vec::with_capacity(touched_paths.len());
        for path in touched_paths {
            let relative = Self::validate_relative(path)?;
            let relative_text = relative.to_string_lossy().replace('\\', "/");
            let entry = self
                .capture_entry(
                    repo,
                    &relative_text,
                    nod_domain::config_intent::FileAction::Updated,
                )
                .await?;
            entries.push(entry);
        }
        let common = self.common_dir(repo).await?;
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(".nod-patch-{}-{counter}.tmp", std::process::id());
        let temp_path = common.join(&temp_name);
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp_path)
                .map_err(|error| {
                    NodError::config_layer(
                        "config.write_failed",
                        format!("cannot create patch temp file: {error}"),
                    )
                })?;
            if let Err(error) = file.write_all(patch).and_then(|_| file.sync_all()) {
                let _ = std::fs::remove_file(&temp_path);
                return Err(NodError::config_layer(
                    "config.write_failed",
                    format!("cannot write patch temp file: {error}"),
                ));
            }
        }
        let temp_text = temp_path.to_string_lossy().to_string();
        let check = match self
            .git_output(
                repo,
                &[
                    "apply",
                    "--check",
                    "--index",
                    "-p1",
                    "--whitespace=nowarn",
                    "--",
                    &temp_text,
                ],
            )
            .await
        {
            Ok(output) => output,
            Err(error) => {
                let _ = std::fs::remove_file(&temp_path);
                return Err(error);
            }
        };
        if !check.status.success() {
            let _ = std::fs::remove_file(&temp_path);
            return Err(NodError::config_layer(
                "config.patch_does_not_apply",
                format!(
                    "patch does not apply cleanly: {}",
                    String::from_utf8_lossy(&check.stderr).trim()
                ),
            ));
        }
        let applied = self
            .git_output(
                repo,
                &[
                    "apply",
                    "--index",
                    "-p1",
                    "--whitespace=nowarn",
                    "--",
                    &temp_text,
                ],
            )
            .await;
        let _ = std::fs::remove_file(&temp_path);
        let applied = match applied {
            Ok(output) => output,
            Err(error) => {
                self.restore_or_error(
                    repo,
                    &WriteReceipt {
                        entries: entries.clone(),
                        staged: Vec::new(),
                    },
                )
                .await?;
                return Err(error);
            }
        };
        if !applied.status.success() {
            self.restore_or_error(
                repo,
                &WriteReceipt {
                    entries: entries.clone(),
                    staged: Vec::new(),
                },
            )
            .await?;
            return Err(NodError::config_layer(
                "config.patch_does_not_apply",
                format!(
                    "patch could not be applied: {}",
                    String::from_utf8_lossy(&applied.stderr).trim()
                ),
            ));
        }
        let mut staged: Vec<String> = touched_paths.to_vec();
        staged.sort();
        staged.dedup();
        Ok(WriteReceipt { entries, staged })
    }

    async fn write(&self, repo: &Path, writes: &[IntentWrite]) -> Result<WriteReceipt, NodError> {
        self.ensure_git_repo(repo).await?;
        let mut entries = Vec::with_capacity(writes.len());
        let mut written: Vec<WriteReceiptEntry> = Vec::new();
        for write in writes {
            let relative = self.intent_relative_path(&write.id);
            let target = match Self::ensure_inside_repo(repo, Path::new(&relative)) {
                Ok(target) => target,
                Err(error) => {
                    self.restore_or_error(
                        repo,
                        &WriteReceipt {
                            entries: written.clone(),
                            staged: Vec::new(),
                        },
                    )
                    .await?;
                    return Err(error);
                }
            };
            let entry = match self.capture_entry(repo, &relative, write.action).await {
                Ok(entry) => entry,
                Err(error) => {
                    self.restore_or_error(
                        repo,
                        &WriteReceipt {
                            entries: written.clone(),
                            staged: Vec::new(),
                        },
                    )
                    .await?;
                    return Err(error);
                }
            };
            let result = match write.action {
                nod_domain::config_intent::FileAction::Created
                | nod_domain::config_intent::FileAction::Updated => {
                    let document = write.document.as_ref().ok_or_else(|| {
                        NodError::config_layer(
                            "config.write_failed",
                            format!("missing document for `{relative}`"),
                        )
                    })?;
                    let bytes = canonical_bytes(document)?;
                    Self::atomic_write(&target, &bytes, 0o644).map_err(|error| {
                        NodError::config_layer(
                            "config.write_failed",
                            format!("cannot write `{relative}`: {error}"),
                        )
                    })
                }
                nod_domain::config_intent::FileAction::Deleted => {
                    match std::fs::remove_file(&target) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(NodError::config_layer(
                            "config.write_failed",
                            format!("cannot delete `{relative}`: {error}"),
                        )),
                    }
                }
                nod_domain::config_intent::FileAction::Unchanged => Ok(()),
            };
            entries.push(entry.clone());
            written.push(entry);
            if let Err(error) = result {
                self.restore_or_error(
                    repo,
                    &WriteReceipt {
                        entries: written,
                        staged: Vec::new(),
                    },
                )
                .await?;
                return Err(error);
            }
        }
        let staged: Vec<String> = entries
            .iter()
            .filter(|entry| entry.action != nod_domain::config_intent::FileAction::Unchanged)
            .map(|entry| entry.file.clone())
            .collect();
        if !staged.is_empty() {
            let mut args: Vec<&str> = vec!["update-index", "--add", "--remove", "--"];
            args.extend(staged.iter().map(String::as_str));
            let output = self.git_output(repo, &args).await?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                self.restore_or_error(
                    repo,
                    &WriteReceipt {
                        entries: entries.clone(),
                        staged: Vec::new(),
                    },
                )
                .await?;
                return Err(NodError::config_layer(
                    "config.write_failed",
                    format!("cannot stage intent paths: {detail}"),
                ));
            }
        }
        Ok(WriteReceipt { entries, staged })
    }

    async fn restore(
        &self,
        repo: &Path,
        receipt: &WriteReceipt,
    ) -> Result<RestoreReport, NodError> {
        let report = self.restore_entries(repo, &receipt.entries).await;
        if let Some(error) = report.clone().into_failure_error() {
            return Err(error);
        }
        Ok(report)
    }

    async fn status_fingerprint(
        &self,
        repo: &Path,
        exclude: &[String],
    ) -> Result<String, NodError> {
        let output = self
            .git_success(
                repo,
                &["status", "--porcelain=v2", "-z", "--untracked-files=no"],
            )
            .await?;
        let excluded: BTreeSet<&[u8]> = exclude.iter().map(|path| path.as_bytes()).collect();
        let parts: Vec<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .collect();
        let mut index = 0usize;
        let mut kept: Vec<u8> = Vec::new();
        while index < parts.len() {
            let part = parts[index];
            let kind = part.first().copied().unwrap_or(b'?');
            let (path, orig, consumed) = match kind {
                b'1' => {
                    let fields: Vec<&[u8]> = part.splitn(9, |byte| *byte == b' ').collect();
                    (fields.get(8).copied(), None, 1)
                }
                b'2' => {
                    let fields: Vec<&[u8]> = part.splitn(10, |byte| *byte == b' ').collect();
                    let orig = parts.get(index + 1).copied();
                    (fields.get(9).copied(), orig, 2)
                }
                b'u' => {
                    let fields: Vec<&[u8]> = part.splitn(11, |byte| *byte == b' ').collect();
                    (fields.get(10).copied(), None, 1)
                }
                b'?' => (part.get(2..), None, 1),
                _ => (None, None, 1),
            };
            let skip = path.is_some_and(|path| excluded.contains(path))
                || orig.is_some_and(|path| excluded.contains(path));
            if !skip {
                kept.extend_from_slice(part);
                kept.push(0);
                if let Some(orig) = orig {
                    kept.extend_from_slice(orig);
                    kept.push(0);
                }
            }
            index += consumed;
        }
        Ok(crate::config_layer::loader::sha256_hex(&kept))
    }

    async fn write_paths(
        &self,
        repo: &Path,
        writes: &[WorkspaceWrite],
    ) -> Result<WriteReceipt, NodError> {
        self.ensure_git_repo(repo).await?;
        if writes.is_empty() {
            return Ok(WriteReceipt {
                entries: Vec::new(),
                staged: Vec::new(),
            });
        }
        let mut entries: Vec<WriteReceiptEntry> = Vec::new();
        for write in writes {
            let relative = write.path.as_str().to_string();
            let target = match Self::ensure_inside_repo(repo, Path::new(&relative)) {
                Ok(target) => target,
                Err(error) => {
                    self.restore_or_error(
                        repo,
                        &WriteReceipt {
                            entries: entries.clone(),
                            staged: Vec::new(),
                        },
                    )
                    .await?;
                    return Err(error);
                }
            };
            let exists_worktree = match std::fs::symlink_metadata(&target) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        let error = NodError::config_layer(
                            "config.repository_unsupported",
                            format!("refusing to write through symlink `{relative}`"),
                        );
                        self.restore_or_error(
                            repo,
                            &WriteReceipt {
                                entries: entries.clone(),
                                staged: Vec::new(),
                            },
                        )
                        .await?;
                        return Err(error);
                    }
                    if metadata.is_dir() {
                        let error = NodError::config_layer(
                            "config.write_failed",
                            format!("nod path `{relative}` is a directory"),
                        );
                        self.restore_or_error(
                            repo,
                            &WriteReceipt {
                                entries: entries.clone(),
                                staged: Vec::new(),
                            },
                        )
                        .await?;
                        return Err(error);
                    }
                    true
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => {
                    let error = NodError::config_layer(
                        "config.write_failed",
                        format!("cannot inspect `{relative}`: {error}"),
                    );
                    self.restore_or_error(
                        repo,
                        &WriteReceipt {
                            entries: entries.clone(),
                            staged: Vec::new(),
                        },
                    )
                    .await?;
                    return Err(error);
                }
            };
            let previous_index = self.index_entry(repo, &relative).await?;
            let action = match (&write.content, exists_worktree, previous_index.is_some()) {
                (Some(_), true, _) => FileAction::Updated,
                (Some(_), false, _) => FileAction::Created,
                (None, true, _) | (None, false, true) => FileAction::Deleted,
                (None, false, false) => FileAction::Unchanged,
            };
            if action == FileAction::Unchanged {
                continue;
            }
            let entry = match self.capture_entry(repo, &relative, action).await {
                Ok(entry) => entry,
                Err(error) => {
                    self.restore_or_error(
                        repo,
                        &WriteReceipt {
                            entries: entries.clone(),
                            staged: Vec::new(),
                        },
                    )
                    .await?;
                    return Err(error);
                }
            };
            let result = match &write.content {
                Some(bytes) => Self::atomic_write(&target, bytes, 0o644).map_err(|error| {
                    NodError::config_layer(
                        "config.write_failed",
                        format!("cannot write `{relative}`: {error}"),
                    )
                }),
                None => match std::fs::remove_file(&target) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(NodError::config_layer(
                        "config.write_failed",
                        format!("cannot delete `{relative}`: {error}"),
                    )),
                },
            };
            entries.push(entry);
            if let Err(error) = result {
                self.restore_or_error(
                    repo,
                    &WriteReceipt {
                        entries: entries.clone(),
                        staged: Vec::new(),
                    },
                )
                .await?;
                return Err(error);
            }
        }
        let mut staged: Vec<String> = entries.iter().map(|entry| entry.file.clone()).collect();
        staged.sort();
        if !staged.is_empty() {
            let mut args: Vec<&str> = vec!["update-index", "--add", "--remove", "--"];
            args.extend(staged.iter().map(String::as_str));
            let output = self.git_output(repo, &args).await?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                self.restore_or_error(
                    repo,
                    &WriteReceipt {
                        entries: entries.clone(),
                        staged: Vec::new(),
                    },
                )
                .await?;
                return Err(NodError::config_layer(
                    "config.write_failed",
                    format!("cannot stage nod paths: {detail}"),
                ));
            }
        }
        Ok(WriteReceipt { entries, staged })
    }

    async fn index_tree(&self, repo: &Path) -> Result<String, NodError> {
        self.ensure_git_repo(repo).await?;
        let output = self.git_output(repo, &["write-tree"]).await?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.write_failed",
                format!(
                    "git write-tree failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        let tree = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if tree.is_empty() {
            return Err(NodError::config_layer(
                "config.write_failed",
                "git write-tree returned an empty tree id",
            ));
        }
        Ok(tree)
    }

    async fn head_ref(&self, repo: &Path) -> Result<HeadRef, NodError> {
        self.ensure_git_repo(repo).await?;
        let commit_output = self
            .git_output(repo, &["rev-parse", "--verify", "HEAD^{commit}"])
            .await?;
        if !commit_output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "HEAD does not resolve to a commit",
            ));
        }
        let commit = String::from_utf8_lossy(&commit_output.stdout)
            .trim()
            .to_string();
        let branch_output = self
            .git_output(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await?;
        let branch = if branch_output.status.success() {
            let name = String::from_utf8_lossy(&branch_output.stdout)
                .trim()
                .to_string();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        } else {
            None
        };
        Ok(HeadRef { commit, branch })
    }

    async fn tracked_clean_except(&self, repo: &Path, paths: &[String]) -> Result<bool, NodError> {
        self.ensure_git_repo(repo).await?;
        let output = self
            .git_success(
                repo,
                &["status", "--porcelain=v2", "-z", "--untracked-files=no"],
            )
            .await?;
        let excluded: BTreeSet<&[u8]> = paths.iter().map(String::as_bytes).collect();
        let parts: Vec<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .collect();
        let mut index = 0usize;
        while index < parts.len() {
            let part = parts[index];
            let kind = part.first().copied().unwrap_or(b'?');
            let check = |xy: &[u8], path: &[u8]| -> bool {
                excluded.contains(path) && xy.get(1).copied() == Some(b'.')
            };
            let clean = match kind {
                b'1' => {
                    let fields: Vec<&[u8]> = part.splitn(9, |byte| *byte == b' ').collect();
                    let xy = fields.get(1).copied().unwrap_or(b"");
                    let path = fields.get(8).copied().unwrap_or(b"");
                    check(xy, path)
                }
                b'2' => {
                    let fields: Vec<&[u8]> = part.splitn(10, |byte| *byte == b' ').collect();
                    let xy = fields.get(1).copied().unwrap_or(b"");
                    let path = fields.get(9).copied().unwrap_or(b"");
                    let orig = parts.get(index + 1).copied().unwrap_or(b"");
                    check(xy, path) && check(xy, orig)
                }
                b'u' => false,
                _ => false,
            };
            if !clean {
                return Ok(false);
            }
            index += match kind {
                b'2' => 2,
                _ => 1,
            };
        }
        Ok(true)
    }

    async fn commit(&self, repo: &Path, spec: &CommitSpec) -> Result<CommitReceipt, NodError> {
        self.ensure_git_repo(repo).await?;
        for key in ["user.name", "user.email"] {
            let output = self.git_output(repo, &["config", "--get", key]).await?;
            if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim().is_empty()
            {
                return Err(NodError::config_layer(
                    "config.git_identity_missing",
                    format!("git {key} must be configured before committing intents"),
                ));
            }
        }
        let pre_head = self.head_ref(repo).await?;
        if pre_head.commit != spec.head {
            return Err(NodError::config_layer(
                "config.head_moved",
                format!(
                    "HEAD moved from {} to {} since the proposal was proved",
                    spec.head, pre_head.commit
                ),
            ));
        }
        if matches!(spec.target, CommitTarget::CurrentBranch) && pre_head.branch.is_none() {
            return Err(NodError::config_layer(
                "config.head_detached",
                "HEAD is detached; use --branch or check out a branch before committing",
            ));
        }
        let sign_output = self
            .git_output(repo, &["config", "--bool", "--get", "commit.gpgSign"])
            .await?;
        let signing = sign_output.status.success()
            && String::from_utf8_lossy(&sign_output.stdout).trim() == "true";
        let mut args: Vec<String> = vec!["commit-tree".to_string()];
        if signing {
            args.push("-S".to_string());
        }
        args.push(spec.tree.clone());
        args.push("-p".to_string());
        args.push(spec.head.clone());
        args.push("-F".to_string());
        args.push("-".to_string());
        let output = self
            .git_with_stdin(repo, &args, spec.message.as_bytes())
            .await?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let code = if signing {
                "config.signing_failed"
            } else {
                "config.commit_failed"
            };
            return Err(NodError::config_layer(
                code,
                if signing {
                    format!("git commit-tree signing failed: {detail}")
                } else {
                    format!("git commit-tree failed: {detail}")
                },
            ));
        }
        let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if commit.is_empty() {
            return Err(NodError::config_layer(
                "config.commit_failed",
                "git commit-tree returned an empty commit id",
            ));
        }
        let (branch, branch_created) = match &spec.target {
            CommitTarget::CurrentBranch => {
                let head = self.head_ref(repo).await?;
                if head.commit != spec.head {
                    return Err(NodError::config_layer(
                        "config.head_moved",
                        format!(
                            "HEAD moved from {} to {} since the proposal was proved",
                            spec.head, head.commit
                        ),
                    ));
                }
                let branch = head.branch.ok_or_else(|| {
                    NodError::config_layer(
                        "config.head_detached",
                        "HEAD is detached; use --branch or check out a branch before committing",
                    )
                })?;
                let ref_name = format!("refs/heads/{branch}");
                let update = self
                    .git_output(repo, &["update-ref", &ref_name, &commit, &spec.head])
                    .await?;
                if !update.status.success() {
                    return Err(NodError::config_layer(
                        "config.head_moved",
                        format!(
                            "cannot update `{ref_name}` compare-and-set: {}",
                            String::from_utf8_lossy(&update.stderr).trim()
                        ),
                    ));
                }
                (Some(branch), false)
            }
            CommitTarget::NewBranch(branch) => {
                let check = self
                    .git_output(repo, &["check-ref-format", "--branch", branch.as_str()])
                    .await?;
                if !check.status.success() {
                    return Err(NodError::config_layer(
                        "config.branch_invalid",
                        format!("git rejected branch name `{branch}`"),
                    ));
                }
                let ref_name = branch.ref_name();
                let existing = self
                    .git_output(
                        repo,
                        &[
                            "rev-parse",
                            "--verify",
                            "--quiet",
                            &format!("{ref_name}^{{commit}}"),
                        ],
                    )
                    .await?;
                if existing.status.success() {
                    return Err(NodError::config_layer(
                        "config.branch_exists",
                        format!("branch `{branch}` already exists"),
                    ));
                }
                let update = self
                    .git_output(
                        repo,
                        &[
                            "update-ref",
                            &ref_name,
                            &commit,
                            "0000000000000000000000000000000000000000",
                        ],
                    )
                    .await?;
                if !update.status.success() {
                    let detail = String::from_utf8_lossy(&update.stderr).trim().to_string();
                    let recheck = self
                        .git_output(
                            repo,
                            &[
                                "rev-parse",
                                "--verify",
                                "--quiet",
                                &format!("{ref_name}^{{commit}}"),
                            ],
                        )
                        .await?;
                    if recheck.status.success() {
                        return Err(NodError::config_layer(
                            "config.branch_exists",
                            format!("branch `{branch}` already exists"),
                        ));
                    }
                    return Err(NodError::config_layer(
                        "config.commit_failed",
                        format!("cannot create branch `{branch}`: {detail}"),
                    ));
                }
                (Some(branch.as_str().to_string()), true)
            }
        };
        Ok(CommitReceipt {
            schema_version: nod_domain::config_workspace::CFG4_REPORT_SCHEMA_VERSION,
            commit,
            tree: spec.tree.clone(),
            branch,
            branch_created,
            proposal_digest: spec.proposal_digest.clone(),
            intent_set_digest: spec.intent_set_digest.clone(),
            operation: spec.operation.clone(),
            reverts: spec.reverts.clone(),
            touched_paths: spec.touched_paths.clone(),
            restored: false,
            recovered: false,
            message: spec.message.clone(),

            warnings: Vec::new(),
        })
    }

    async fn restore_to_head(&self, repo: &Path, paths: &[String]) -> Result<(), NodError> {
        self.ensure_git_repo(repo).await?;
        for path in paths {
            let relative = Self::validate_relative(path)?;
            let relative_text = relative.to_string_lossy().replace('\\', "/");
            let exists = self
                .git_output(repo, &["cat-file", "-e", &format!("HEAD:{relative_text}")])
                .await?;
            if exists.status.success() {
                let restore = self
                    .git_output(
                        repo,
                        &[
                            "restore",
                            "--source=HEAD",
                            "--staged",
                            "--worktree",
                            "--",
                            &relative_text,
                        ],
                    )
                    .await?;
                if !restore.status.success() {
                    return Err(NodError::config_layer(
                        "config.restore_failed",
                        format!(
                            "cannot restore `{relative_text}` to HEAD: {}",
                            String::from_utf8_lossy(&restore.stderr).trim()
                        ),
                    ));
                }
            } else {
                let remove_index = self
                    .git_output(
                        repo,
                        &["update-index", "--force-remove", "--", &relative_text],
                    )
                    .await?;
                if !remove_index.status.success() {
                    return Err(NodError::config_layer(
                        "config.restore_failed",
                        format!(
                            "cannot remove `{relative_text}` from the index: {}",
                            String::from_utf8_lossy(&remove_index.stderr).trim()
                        ),
                    ));
                }
                let target = repo.join(&relative);
                match std::fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(NodError::config_layer(
                            "config.restore_failed",
                            format!("cannot remove `{relative_text}` from the worktree: {error}"),
                        ))
                    }
                }
            }
        }
        Ok(())
    }

    async fn commit_intent_diff(
        &self,
        repo: &Path,
        rev: &str,
    ) -> Result<CommitIntentDiff, NodError> {
        self.ensure_git_repo(repo).await?;
        if let Ok(output) = self
            .git_output(repo, &["show", "-s", "--format=%B", rev])
            .await
        {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                let trailer = format!("{}:", nod_domain::config_workspace::TRAILER_PATCH_DIGEST);
                if text
                    .lines()
                    .any(|line| line.trim_start().starts_with(&trailer))
                {
                    return Err(NodError::config_layer(
                        "config.undo_unsupported",
                        format!(
                            "commit `{rev}` carries a verified patch; use `git revert` and `nod config check --full`"
                        ),
                    ));
                }
            }
        }
        let info = self.rev_info(repo, rev).await.map_err(|error| {
            let detail = match error {
                NodError::ConfigLayer { detail, .. } => detail,
                other => other.to_string(),
            };
            NodError::config_layer(
                "config.undo_unsupported",
                format!("cannot resolve commit `{rev}`: {detail}"),
            )
        })?;
        if info.parents.len() != 1 {
            return Err(NodError::config_layer(
                "config.undo_unsupported",
                format!(
                    "undo requires a commit with exactly one parent; `{rev}` has {}",
                    info.parents.len()
                ),
            ));
        }
        let parent = info.parents[0].clone();
        let diff_output = self
            .git_output(
                repo,
                &[
                    "diff-tree",
                    "--no-commit-id",
                    "-r",
                    "--no-renames",
                    "-z",
                    "--name-status",
                    &parent,
                    &info.commit,
                ],
            )
            .await?;
        if !diff_output.status.success() {
            return Err(NodError::config_layer(
                "config.undo_unsupported",
                format!(
                    "cannot diff commit `{rev}`: {}",
                    String::from_utf8_lossy(&diff_output.stderr).trim()
                ),
            ));
        }
        let parts: Vec<&[u8]> = diff_output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .collect();
        if !parts.len().is_multiple_of(2) {
            return Err(NodError::config_layer(
                "config.invalid_result",
                "unexpected git diff-tree output shape",
            ));
        }
        let mut touched_paths = Vec::new();
        for pair in parts.chunks_exact(2) {
            let _status = String::from_utf8_lossy(pair[0]).to_string();
            let path = String::from_utf8_lossy(pair[1]).to_string();
            if path == "nod/intents/.gitkeep" {
                touched_paths.push(path);
                continue;
            }
            let Some(file) = path.strip_prefix("nod/intents/") else {
                return Err(NodError::config_layer(
                    "config.undo_unsupported",
                    format!("commit touches non-intent path `{path}`"),
                ));
            };
            let Some(stem) = file.strip_suffix(".json") else {
                return Err(NodError::config_layer(
                    "config.undo_unsupported",
                    format!("commit touches non-intent file `{path}`"),
                ));
            };
            if IntentId::parse(stem).is_err() {
                return Err(NodError::config_layer(
                    "config.undo_unsupported",
                    format!("commit touches non-intent file `{path}`"),
                ));
            }
            touched_paths.push(path);
        }
        touched_paths.sort();
        touched_paths.dedup();
        let before = self.read_intent_set_at(repo, &parent).await?;
        let after = self.read_intent_set_at(repo, &info.commit).await?;
        Ok(CommitIntentDiff {
            commit: info.commit,
            parent,
            before,
            after,
            touched_paths,
        })
    }

    async fn rev_info(&self, repo: &Path, rev: &str) -> Result<RevInfo, NodError> {
        self.ensure_git_repo(repo).await?;
        if rev.trim().is_empty() || rev.starts_with('-') {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("invalid revision `{rev}`"),
            ));
        }
        let spec = format!("{rev}^{{commit}}");
        let commit_output = self
            .git_output(repo, &["rev-parse", "--verify", &spec])
            .await?;
        if !commit_output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve revision `{rev}`"),
            ));
        }
        let commit = String::from_utf8_lossy(&commit_output.stdout)
            .trim()
            .to_string();
        let tree_output = self
            .git_output(repo, &["rev-parse", &format!("{commit}^{{tree}}")])
            .await?;
        if !tree_output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve tree of revision `{rev}`"),
            ));
        }
        let tree = String::from_utf8_lossy(&tree_output.stdout)
            .trim()
            .to_string();
        let parents_output = self
            .git_output(repo, &["rev-list", "--parents", "-n", "1", &commit])
            .await?;
        if !parents_output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot read parents of revision `{rev}`"),
            ));
        }
        let parents_text = String::from_utf8_lossy(&parents_output.stdout)
            .trim()
            .to_string();
        let mut fields = parents_text.split_whitespace();
        let first = fields.next().unwrap_or("");
        if first != commit {
            return Err(NodError::config_layer(
                "config.invalid_result",
                "unexpected git rev-list output shape",
            ));
        }
        let parents = fields.map(str::to_string).collect();
        Ok(RevInfo {
            commit,
            tree,
            parents,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_intent::{validate_document, IntentOp, IntentScope, IntentValue};
    use nod_domain::config_layer::OptionPath;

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
        git(dir, &["config", "user.name", "Test User"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        std::fs::write(dir.join("README.md"), "repo\n").unwrap();
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-qm", "init"]);
    }

    fn git_out(repo: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write_doc(id: &str, data: bool) -> IntentDocument {
        let document = IntentDocument {
            schema_version: 1,
            id: IntentId::parse(id).unwrap(),
            surface: "nixos".into(),
            scope: IntentScope::new(vec!["device".into()]),
            path: Some(OptionPath::new(vec!["a".into(), "b".into()]).unwrap()),
            op: IntentOp::Set,
            value: Some(IntentValue::literal(serde_json::json!(data))),
            reason: "repo test".into(),
            actor: "user:test".into(),
            order: None,
            provenance: None,
            module: None,
            freeze: None,
        };
        validate_document(&document).unwrap();
        document
    }

    #[tokio::test]
    async fn write_stage_restore_is_byte_and_index_exact_for_absent_tracked_staged() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
        let adapter = GitIntentRepo::new("nod/intents");

        // Prior absent path.
        let created = IntentWrite {
            id: IntentId::parse("set-a").unwrap(),
            action: nod_domain::config_intent::FileAction::Created,
            document: Some(write_doc("set-a", true)),
        };
        let receipt = adapter
            .write(repo, std::slice::from_ref(&created))
            .await
            .unwrap();
        let path = repo.join("nod/intents/set-a.json");
        assert!(path.is_file());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            canonical_bytes(&created.document.unwrap()).unwrap()
        );
        let staged = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["status", "--porcelain"])
                .output()
                .unwrap()
                .stdout,
        )
        .to_string();
        assert!(staged.contains("A  nod/intents/set-a.json"), "{staged}");
        assert_eq!(receipt.staged, vec!["nod/intents/set-a.json"]);
        adapter.restore(repo, &receipt).await.unwrap();
        assert!(!path.exists());
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(!status.contains("set-a.json"), "{status}");

        // Prior tracked path with a committed content.
        std::fs::write(&path, "old\n").unwrap();
        git(repo, &["add", "nod/intents/set-a.json"]);
        git(repo, &["commit", "-qm", "intent"]);
        let update = IntentWrite {
            id: IntentId::parse("set-a").unwrap(),
            action: nod_domain::config_intent::FileAction::Updated,
            document: Some(write_doc("set-a", false)),
        };
        let receipt = adapter.write(repo, &[update]).await.unwrap();
        assert_ne!(std::fs::read(&path).unwrap(), b"old\n");
        adapter.restore(repo, &receipt).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old\n");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&status.stdout).trim().is_empty());

        // Prior staged-new state (index entry with blob, no HEAD entry).
        let other = repo.join("nod/intents/set-b.json");
        std::fs::write(&other, "staged\n").unwrap();
        git(repo, &["add", "nod/intents/set-b.json"]);
        let create_b = IntentWrite {
            id: IntentId::parse("set-b").unwrap(),
            action: nod_domain::config_intent::FileAction::Created,
            document: Some(write_doc("set-b", true)),
        };
        let receipt = adapter.write(repo, &[create_b]).await.unwrap();
        adapter.restore(repo, &receipt).await.unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"staged\n");
        let staged = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["status", "--porcelain"])
                .output()
                .unwrap()
                .stdout,
        )
        .to_string();
        assert!(staged.contains("A  nod/intents/set-b.json"), "{staged}");

        // Delete path (retract) restores indexed file.
        let delete = IntentWrite {
            id: IntentId::parse("set-a").unwrap(),
            action: nod_domain::config_intent::FileAction::Deleted,
            document: None,
        };
        let receipt = adapter.write(repo, &[delete]).await.unwrap();
        assert!(!path.exists());
        adapter.restore(repo, &receipt).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old\n");
    }

    #[tokio::test]
    async fn preflight_refuses_symlinks_ignored_unstaged_and_non_git() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let adapter = GitIntentRepo::new("nod/intents");
        let error = adapter
            .preflight(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap_err();
        assert_eq!(
            match error {
                NodError::ConfigLayer { code, .. } => code,
                _ => String::new(),
            },
            "config.repository_unsupported"
        );
        init_repo(repo);
        std::fs::create_dir_all(repo.join("nod/intents")).unwrap();

        // Ignored path.
        std::fs::write(repo.join(".gitignore"), "nod/intents/ignored.json\n").unwrap();
        git(repo, &["add", ".gitignore"]);
        git(repo, &["commit", "-qm", "ignore"]);
        let error = adapter
            .preflight(repo, &["nod/intents/ignored.json".into()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.intents_ignored"
        ));

        // Unstaged edits and symlink.
        let path = repo.join("nod/intents/set-a.json");
        std::fs::write(&path, "one\n").unwrap();
        let error = adapter
            .preflight(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.intent_dirty"
        ));
        git(repo, &["add", "nod/intents/set-a.json"]);
        git(repo, &["commit", "-qm", "intent"]);
        std::fs::write(&path, "unstaged\n").unwrap();
        let error = adapter
            .preflight(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.intent_dirty"
        ));
        std::fs::write(&path, "one\n").unwrap();
        adapter
            .preflight(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap();

        let link = repo.join("nod/intents/link.json");
        std::os::unix::fs::symlink(repo.join("README.md"), &link).unwrap();
        let error = adapter
            .preflight(repo, &["nod/intents/link.json".into()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.repository_unsupported"
        ));

        // Outside-repo traversal.
        let error = adapter
            .preflight(repo, &["../outside.json".into()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.repository_unsupported"
        ));
    }

    #[tokio::test]
    async fn partial_write_failure_rolls_back_prior_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
        let adapter = GitIntentRepo::new("nod/intents");
        // Pre-create a directory at the second target so rename fails.
        std::fs::create_dir_all(repo.join("nod/intents/set-b.json")).unwrap();
        let writes = vec![
            IntentWrite {
                id: IntentId::parse("set-a").unwrap(),
                action: nod_domain::config_intent::FileAction::Created,
                document: Some(write_doc("set-a", true)),
            },
            IntentWrite {
                id: IntentId::parse("set-b").unwrap(),
                action: nod_domain::config_intent::FileAction::Created,
                document: Some(write_doc("set-b", true)),
            },
        ];
        let error = adapter.write(repo, &writes).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.write_failed"
        ));
        assert!(!repo.join("nod/intents/set-a.json").exists());
    }

    #[tokio::test]
    async fn lock_is_exclusive_and_fingerprint_ignores_touched_paths() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
        let adapter = GitIntentRepo::new("nod/intents");
        let guard = adapter
            .lock(repo, Duration::from_millis(100))
            .await
            .unwrap();
        let second = adapter.lock(repo, Duration::from_millis(50)).await;
        assert!(matches!(
            second,
            Err(NodError::ConfigLayer { ref code, .. }) if code == "config.workspace_locked"
        ));
        drop(guard);
        let lock_path = repo.join(".git/nod-config.lock");
        let mode = std::fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _guard = adapter
            .lock(repo, Duration::from_millis(100))
            .await
            .unwrap();

        // Touched path status changes are excluded; other changes change the print.
        std::fs::write(repo.join("README.md"), "changed\n").unwrap();
        let before = adapter
            .status_fingerprint(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap();
        std::fs::write(repo.join("nod/intents/set-a.json"), "new\n").unwrap();
        let after_touched = adapter
            .status_fingerprint(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap();
        assert_eq!(before, after_touched);
        std::fs::write(repo.join("other.txt"), "new tracked file\n").unwrap();
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["add", "other.txt"])
            .status()
            .unwrap();
        let after_other = adapter
            .status_fingerprint(repo, &["nod/intents/set-a.json".into()])
            .await
            .unwrap();
        assert_ne!(before, after_other);
    }

    #[tokio::test]
    async fn write_paths_scaffolds_and_restores_loader_and_gitkeep() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let adapter = GitIntentRepo::new("nod/intents");
        let writes = vec![
            WorkspaceWrite::write(
                nod_domain::config_workspace::NodPath::loader(),
                b"loader bytes\n".to_vec(),
            ),
            WorkspaceWrite::write(nod_domain::config_workspace::NodPath::gitkeep(), Vec::new()),
        ];
        let receipt = adapter.write_paths(repo, &writes).await.unwrap();
        assert_eq!(
            std::fs::read(repo.join("nod/loader.nix")).unwrap(),
            b"loader bytes\n"
        );
        assert!(repo.join("nod/intents/.gitkeep").is_file());
        assert_eq!(
            receipt.staged,
            vec![
                "nod/intents/.gitkeep".to_string(),
                "nod/loader.nix".to_string()
            ]
        );
        assert_eq!(
            adapter.index_tree(repo).await.unwrap(),
            git_out(repo, &["write-tree"])
        );
        adapter.restore(repo, &receipt).await.unwrap();
        assert!(!repo.join("nod/loader.nix").exists());
        assert!(!repo.join("nod/intents/.gitkeep").exists());
        let status = git_out(repo, &["status", "--porcelain", "--untracked-files=all"]);
        assert!(status.is_empty(), "{status}");
    }

    #[tokio::test]
    async fn commit_on_current_branch_cleans_tree_and_branch_mode_restores_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
        std::fs::write(repo.join("nod/intents/.gitkeep"), "").unwrap();
        git(repo, &["add", "nod/intents/.gitkeep"]);
        git(repo, &["commit", "-qm", "layout"]);
        let adapter = GitIntentRepo::new("nod/intents");
        let base = adapter.head_ref(repo).await.unwrap();
        assert_eq!(
            base.branch.as_deref(),
            Some("master").or(base.branch.as_deref())
        );

        let doc = write_doc("set-a", true);
        let bytes = canonical_bytes(&doc).unwrap();
        let receipt = adapter
            .write_paths(
                repo,
                &[WorkspaceWrite::write(
                    nod_domain::config_workspace::NodPath::intent(&doc.id),
                    bytes.clone(),
                )],
            )
            .await
            .unwrap();
        let tree = adapter.index_tree(repo).await.unwrap();
        assert!(adapter
            .tracked_clean_except(repo, &receipt.staged)
            .await
            .unwrap());
        let message = "commit intents\n\nreason\n\nNod-Operation: propose\n";
        let spec = CommitSpec {
            head: base.commit.clone(),
            tree: tree.clone(),
            target: CommitTarget::CurrentBranch,
            message: message.to_string(),
            proposal_digest: "a".repeat(64),
            intent_set_digest: "set".into(),
            operation: "propose".into(),
            reverts: Vec::new(),
            touched_paths: receipt.staged.clone(),
        };
        let committed = adapter.commit(repo, &spec).await.unwrap();
        assert_eq!(committed.tree, tree);
        assert!(!committed.branch_created);
        assert_eq!(
            adapter.head_ref(repo).await.unwrap().commit,
            committed.commit
        );
        assert_eq!(
            git_out(repo, &["show", "-s", "--format=%s", &committed.commit]),
            "commit intents"
        );
        adapter
            .restore_to_head(repo, &receipt.staged)
            .await
            .unwrap();
        let status = git_out(repo, &["status", "--porcelain", "--untracked-files=all"]);
        assert!(status.is_empty(), "{status}");

        // Branch mode: checkout unchanged, touched paths restored byte/index
        // exact and unrelated staged entries untouched.
        std::fs::write(repo.join("unrelated.txt"), "staged\n").unwrap();
        git(repo, &["add", "unrelated.txt"]);
        let before_status = git_out(repo, &["status", "--porcelain=v2", "--untracked-files=all"]);
        let base2 = adapter.head_ref(repo).await.unwrap();
        // Stage a new intent file.
        let doc2 = write_doc("set-b", false);
        adapter
            .write_paths(
                repo,
                &[WorkspaceWrite::write(
                    nod_domain::config_workspace::NodPath::intent(&doc2.id),
                    canonical_bytes(&doc2).unwrap(),
                )],
            )
            .await
            .unwrap();
        let tree2 = adapter.index_tree(repo).await.unwrap();
        let branch = nod_domain::config_workspace::BranchName::parse("nod/abcdef123456").unwrap();
        let spec2 = CommitSpec {
            head: base2.commit.clone(),
            tree: tree2.clone(),
            target: CommitTarget::NewBranch(branch.clone()),
            message: "branch commit\n".into(),
            proposal_digest: "b".repeat(64),
            intent_set_digest: "set2".into(),
            operation: "propose".into(),
            reverts: Vec::new(),
            touched_paths: vec!["nod/intents/set-b.json".into()],
        };
        let committed2 = adapter.commit(repo, &spec2).await.unwrap();
        assert!(committed2.branch_created);
        assert_eq!(committed2.branch.as_deref(), Some("nod/abcdef123456"));
        assert_eq!(adapter.head_ref(repo).await.unwrap().commit, base2.commit);
        assert_eq!(
            git_out(repo, &["rev-parse", "refs/heads/nod/abcdef123456"]),
            committed2.commit
        );
        // Touched path restored to HEAD (absent), unrelated staged path stayed.
        adapter
            .restore_to_head(repo, &["nod/intents/set-b.json".into()])
            .await
            .unwrap();
        assert!(!repo.join("nod/intents/set-b.json").exists());
        assert!(repo.join("unrelated.txt").exists());
        let after_status = git_out(repo, &["status", "--porcelain=v2", "--untracked-files=all"]);
        assert!(after_status.contains("unrelated.txt"));
        assert!(!after_status.contains("set-b.json"));
        let _ = before_status;
        // Branch exists -> create-only refusal.
        let error = adapter.commit(repo, &spec2).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.branch_exists"
        ));
    }

    #[tokio::test]
    async fn commit_head_mismatch_detached_and_cas_race_are_typed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let adapter = GitIntentRepo::new("nod/intents");
        let head = adapter.head_ref(repo).await.unwrap();
        let tree = adapter.index_tree(repo).await.unwrap();
        let spec = CommitSpec {
            head: "0".repeat(40),
            tree,
            target: CommitTarget::CurrentBranch,
            message: "x\n".into(),
            proposal_digest: "c".repeat(64),
            intent_set_digest: "s".into(),
            operation: "propose".into(),
            reverts: Vec::new(),
            touched_paths: Vec::new(),
        };
        let error = adapter.commit(repo, &spec).await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.head_moved")
        );
        // Detached HEAD refuses current-branch commit.
        git(repo, &["checkout", "-q", "--detach", &head.commit]);
        let tree = adapter.index_tree(repo).await.unwrap();
        let spec = CommitSpec {
            head: head.commit.clone(),
            tree,
            target: CommitTarget::CurrentBranch,
            ..spec
        };
        let error = adapter.commit(repo, &spec).await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.head_detached")
        );
        // Invalid branch name rejected before any ref creation.
        let bad =
            CommitTarget::NewBranch(nod_domain::config_workspace::BranchName::parse("ok").unwrap());
        // Make the branch exist to observe create-only behavior even detached.
        git(repo, &["branch", "ok"]);
        let spec = CommitSpec {
            target: bad,
            ..spec
        };
        let error = adapter.commit(repo, &spec).await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.branch_exists")
        );
        // Missing identity (empty configured name is refused).
        git(repo, &["config", "user.name", ""]);
        let error = adapter.commit(repo, &spec).await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.git_identity_missing")
        );
    }

    #[tokio::test]
    async fn signing_is_attempted_only_when_gpg_sign_is_set() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let adapter = GitIntentRepo::new("nod/intents");
        let head = adapter.head_ref(repo).await.unwrap();
        let tree = adapter.index_tree(repo).await.unwrap();
        let log = dir.path().join("gpg.log");
        let stub = dir.path().join("fake-gpg");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 1\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let make_spec = || CommitSpec {
            head: head.commit.clone(),
            tree: tree.clone(),
            target: CommitTarget::CurrentBranch,
            message: "signed\n".into(),
            proposal_digest: "d".repeat(64),
            intent_set_digest: "s".into(),
            operation: "propose".into(),
            reverts: Vec::new(),
            touched_paths: Vec::new(),
        };
        // gpgSign false: no signing attempted and commit succeeds.
        git(repo, &["config", "gpg.program", stub.to_str().unwrap()]);
        let receipt = adapter.commit(repo, &make_spec()).await.unwrap();
        assert!(receipt.commit.len() >= 40);
        assert!(!log.exists());
        // gpgSign true: signing is attempted and refusal is typed.
        git(repo, &["config", "commit.gpgSign", "true"]);
        let head = adapter.head_ref(repo).await.unwrap();
        let tree = adapter.index_tree(repo).await.unwrap();
        let spec = CommitSpec {
            head: head.commit.clone(),
            tree,
            ..make_spec()
        };
        let error = adapter.commit(repo, &spec).await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.signing_failed")
        );
        assert!(!std::fs::read_to_string(&log).unwrap().trim().is_empty());
    }

    #[tokio::test]
    async fn commit_intent_diff_validates_parents_paths_and_odd_names() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        std::fs::create_dir_all(repo.join("nod/loader.nix.d")).unwrap();
        std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
        let doc = write_doc("set-a", true);
        std::fs::write(
            repo.join("nod/intents/set-a.json"),
            canonical_bytes(&doc).unwrap(),
        )
        .unwrap();
        git(repo, &["add", "nod/intents/set-a.json"]);
        git(repo, &["commit", "-qm", "add intent"]);
        let adapter = GitIntentRepo::new("nod/intents");
        let diff = adapter.commit_intent_diff(repo, "HEAD").await.unwrap();
        assert!(!diff.parent.is_empty());
        assert!(diff.before.is_empty());
        assert_eq!(diff.after.get(&doc.id), Some(&doc));
        assert_eq!(diff.touched_paths, vec!["nod/intents/set-a.json"]);
        // Root commit has no parent -> unsupported.
        let root = git_out(repo, &["rev-list", "--max-parents=0", "HEAD"]);
        let error = adapter.commit_intent_diff(repo, &root).await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.undo_unsupported")
        );
        // Commit touching a non-intent path -> unsupported.
        std::fs::write(repo.join("README.md"), "changed\n").unwrap();
        git(repo, &["add", "README.md"]);
        git(repo, &["commit", "-qm", "readme"]);
        let error = adapter.commit_intent_diff(repo, "HEAD").await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.undo_unsupported")
        );
        // Commit touching an odd non-intent filename inside nod/intents -> unsupported (z parsing).
        std::fs::write(repo.join("nod/intents/odd name.json"), "{}\n").unwrap();
        git(repo, &["add", "nod/intents/odd name.json"]);
        git(repo, &["commit", "-qm", "odd"]);
        let error = adapter.commit_intent_diff(repo, "HEAD").await.unwrap_err();
        assert!(
            matches!(error, NodError::ConfigLayer { ref code, .. } if code == "config.undo_unsupported")
        );
        // Reset the invalid-file commit before testing a valid mixed commit.
        git(repo, &["reset", "-q", "--hard", "HEAD~1"]);
        // Commit touching .gitkeep plus an intent still inverts the intent.
        std::fs::write(repo.join("nod/intents/.gitkeep"), "").unwrap();
        std::fs::write(
            repo.join("nod/intents/set-a.json"),
            canonical_bytes(&write_doc("set-a", false)).unwrap(),
        )
        .unwrap();
        git(
            repo,
            &["add", "nod/intents/.gitkeep", "nod/intents/set-a.json"],
        );
        git(repo, &["commit", "-qm", "keep and modify"]);
        let diff = adapter.commit_intent_diff(repo, "HEAD").await.unwrap();
        assert_eq!(
            diff.before
                .get(&doc.id)
                .unwrap()
                .value
                .as_ref()
                .unwrap()
                .data(),
            &serde_json::json!(true)
        );
        assert_eq!(
            diff.after
                .get(&doc.id)
                .unwrap()
                .value
                .as_ref()
                .unwrap()
                .data(),
            &serde_json::json!(false)
        );
        assert!(diff
            .touched_paths
            .contains(&"nod/intents/.gitkeep".to_string()));
        // Non-commit revision and repo root mismatch are typed.
        let nested = repo.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let error = adapter.head_ref(&nested).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.repository_unsupported"
        ));
    }

    fn git_raw(repo: &Path, args: &[&str]) -> Vec<u8> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        output.stdout
    }

    #[tokio::test]
    async fn patch_apply_is_byte_index_exact_with_crlf_and_odd_names() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init_repo(repo);
        let adapter = GitIntentRepo::new("nod/intents");
        let spaced = "dir with space/hand file.nix";
        std::fs::create_dir_all(repo.join("dir with space")).unwrap();
        let original_spaced = b"value = \"old\";\r\nother\r\n".to_vec();
        std::fs::write(repo.join(spaced), &original_spaced).unwrap();
        let unicode = "caf\u{e9}.nix";
        std::fs::write(repo.join(unicode), "old\n").unwrap();
        git(repo, &["add", "dir with space", unicode]);
        git(repo, &["commit", "-qm", "files"]);
        // Symlinks are not regular files at HEAD.
        std::os::unix::fs::symlink(spaced, repo.join("link.nix")).unwrap();
        git(repo, &["add", "link.nix"]);
        git(repo, &["commit", "-qm", "link"]);
        assert!(adapter
            .path_tracked_regular_at_head(repo, spaced)
            .await
            .unwrap());
        assert!(adapter
            .path_tracked_regular_at_head(repo, unicode)
            .await
            .unwrap());
        assert!(!adapter
            .path_tracked_regular_at_head(repo, "link.nix")
            .await
            .unwrap());
        assert!(!adapter
            .path_tracked_regular_at_head(repo, "missing.nix")
            .await
            .unwrap());

        let modified_spaced = b"value = \"new\";\r\nother\r\n".to_vec();
        std::fs::write(repo.join(spaced), &modified_spaced).unwrap();
        std::fs::write(repo.join(unicode), "new\n").unwrap();
        let patch = git_raw(repo, &["diff", "--no-color", "--", spaced, unicode]);
        assert!(!patch.is_empty());
        git(repo, &["checkout", "--", spaced, unicode]);

        let touched = vec![unicode.to_string(), spaced.to_string()];
        let receipt = adapter.apply_patch(repo, &patch, &touched).await.unwrap();
        assert_eq!(std::fs::read(repo.join(spaced)).unwrap(), modified_spaced);
        assert_eq!(
            std::fs::read(repo.join(unicode)).unwrap(),
            b"new\n".to_vec()
        );
        let staged = git_raw(
            repo,
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "--cached",
                "--name-only",
            ],
        );
        let staged = String::from_utf8_lossy(&staged);
        assert!(staged.lines().any(|line| line == spaced), "{staged}");
        assert!(staged.lines().any(|line| line == unicode), "{staged}");
        // No temp patch file remains under .git.
        let leftovers: Vec<_> = std::fs::read_dir(repo.join(".git"))
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".nod-patch")
            })
            .collect();
        assert!(leftovers.is_empty());

        let report = adapter.restore(repo, &receipt).await.unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(std::fs::read(repo.join(spaced)).unwrap(), original_spaced);
        assert_eq!(
            std::fs::read(repo.join(unicode)).unwrap(),
            b"old\n".to_vec()
        );
        assert!(git_raw(repo, &["diff", "--cached", "--quiet"]).is_empty());
        assert!(git_raw(repo, &["diff", "--quiet"]).is_empty());

        // A patch that does not apply reports patch_does_not_apply and
        // leaves worktree and index untouched.
        let bad = b"diff --git a/nope.txt b/nope.txt\n--- a/nope.txt\n+++ b/nope.txt\n@@ -1 +1 @@\n-a\n+b\n";
        let error = adapter
            .apply_patch(repo, bad, &["nope.txt".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.patch_does_not_apply"
        ));
        assert!(git_raw(repo, &["diff", "--quiet"]).is_empty());

        // Commits carrying Nod-Patch-Digest fail undo as unsupported.
        git(
            repo,
            &[
                "commit",
                "--allow-empty",
                "-qm",
                "release patch\n\nNod-Patch-Digest: abcdef",
            ],
        );
        let error = adapter.commit_intent_diff(repo, "HEAD").await.unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.undo_unsupported"
        ));
    }
}
