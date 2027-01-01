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
    canonical_bytes, IndexEntry, IntentDocument, IntentId, IntentSet, IntentWrite, RestoreFailure,
    RestoreReport, WriteReceipt, WriteReceiptEntry,
};
use nod_domain::config_layer::SourceState;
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
        command.arg("-C").arg(repo).args(args);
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
        Ok(())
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
        std::fs::write(dir.join("README.md"), "repo\n").unwrap();
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-qm", "init"]);
    }

    fn write_doc(id: &str, data: bool) -> IntentDocument {
        let document = IntentDocument {
            schema_version: 1,
            id: IntentId::parse(id).unwrap(),
            surface: "nixos".into(),
            scope: IntentScope {
                systems: vec!["device".into()],
            },
            path: OptionPath::new(vec!["a".into(), "b".into()]).unwrap(),
            op: IntentOp::Set,
            value: IntentValue::literal(serde_json::json!(data)),
            reason: "repo test".into(),
            actor: "user:test".into(),
            order: None,
            provenance: None,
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
}
