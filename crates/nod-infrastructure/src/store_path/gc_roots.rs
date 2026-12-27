//! Shared Nix GC-root lease/root management.
//!
//! Temporary export/import leases live under a lease directory and persistent
//! import roots under a roots directory. Links are registered with
//! `nix-store --add-root -r`; derivation roots use the shared anchor logic so
//! rooting a `.drv` never realizes/builds it. Cleanup removes stale temporary
//! links while leaving persistent roots untouched.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use uuid::Uuid;

use nod_domain::ports::store_path::StorePathGcLeasePort;
use nod_domain::store_path::{
    path_hash_key, validate_nix_store_path, StorePathError, StorePathGcLease,
    StorePathGcLeaseEntry, StorePathLeaseKind,
};

use crate::state::shared::ensure_shared_dir;

static GC_ROOT_ANCHOR_SEQ: AtomicU64 = AtomicU64::new(0);

fn gc_process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    let result = unsafe { libc::kill(pid as i32, 0) };
    if result == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
}

/// Local Nix GC-root lease/persistent-root adapter.
#[derive(Debug, Clone)]
pub struct LocalStorePathGcRoots {
    store_root: Option<PathBuf>,
    leases_dir: PathBuf,
    roots_dir: PathBuf,
    nix_store_bin: String,
    stale_lease_ttl_secs: u64,
    free_space_override: Option<u64>,
}

impl LocalStorePathGcRoots {
    /// Creates an adapter for the system store or a custom `--store` root.
    pub fn new(
        store_root: Option<PathBuf>,
        leases_dir: impl Into<PathBuf>,
        roots_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            store_root,
            leases_dir: leases_dir.into(),
            roots_dir: roots_dir.into(),
            nix_store_bin: "nix-store".to_string(),
            stale_lease_ttl_secs: 0,
            free_space_override: None,
        }
    }

    /// Overrides the nix-store binary (tests).
    pub fn with_nix_store_bin(mut self, bin: impl Into<String>) -> Self {
        self.nix_store_bin = bin.into();
        self
    }

    /// Configures stale temporary lease cleanup TTL (0 removes all).
    pub fn with_stale_lease_ttl_secs(mut self, ttl_secs: u64) -> Self {
        self.stale_lease_ttl_secs = ttl_secs;
        self
    }

    /// Test hook overriding available bytes (used by nix adapter composition).
    pub fn with_free_space_override(mut self, bytes: u64) -> Self {
        self.free_space_override = Some(bytes);
        self
    }

    /// Optional store root (`--store <root>`).
    pub fn store_root(&self) -> Option<&Path> {
        self.store_root.as_deref()
    }

    /// Lease directory path.
    pub fn leases_dir(&self) -> &Path {
        &self.leases_dir
    }

    /// Persistent roots directory path.
    pub fn roots_dir(&self) -> &Path {
        &self.roots_dir
    }

    /// Overridden free-space value, when configured.
    pub fn free_space_override(&self) -> Option<u64> {
        self.free_space_override
    }

    fn store_global_args(&self) -> Vec<String> {
        match &self.store_root {
            Some(root) => vec!["--store".into(), root.display().to_string()],
            None => Vec::new(),
        }
    }

    async fn run_nix_store(&self, args: &[String]) -> Result<String, StorePathError> {
        let mut command = Command::new(&self.nix_store_bin);
        command.args(self.store_global_args());
        command.args(args);
        command.kill_on_drop(true);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = command
            .output()
            .await
            .map_err(|error| StorePathError::Nix(format!("cannot launch nix-store: {error}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let lower = stderr.to_ascii_lowercase();
            return Err(if lower.contains("database") || lower.contains("lock") {
                StorePathError::StoreDb(stderr)
            } else if lower.contains("permission denied") || lower.contains("read-only") {
                StorePathError::StorePermissions(stderr)
            } else if lower.contains("don't know how to build these paths")
                || lower.contains("is required, but there is no substituter")
            {
                StorePathError::NotFound(stderr)
            } else {
                StorePathError::GcRoot(format!("nix-store {} failed: {stderr}", args.join(" ")))
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    async fn store_path_is_valid(&self, path: &str) -> Result<bool, StorePathError> {
        let stdout = self
            .run_nix_store(&[
                "--check-validity".into(),
                "--print-invalid".into(),
                path.to_string(),
            ])
            .await?;
        Ok(!stdout.lines().any(|line| line.trim() == path))
    }

    async fn create_gc_root_anchor(&self) -> Result<String, StorePathError> {
        ensure_shared_dir(&self.leases_dir).map_err(|error| {
            StorePathError::GcRoot(format!(
                "cannot create lease directory {}: {error}",
                self.leases_dir.display()
            ))
        })?;
        let seq = GC_ROOT_ANCHOR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .leases_dir
            .join(format!(".anchor-{}-{seq}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.map_err(|error| {
            StorePathError::GcRoot(format!(
                "cannot create GC root anchor directory {}: {error}",
                dir.display()
            ))
        })?;
        let file = dir.join("nod-gc-root-anchor");
        let write_result = tokio::fs::write(&file, b"nod-gc-root-anchor\n").await;
        if let Err(error) = write_result {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(StorePathError::GcRoot(format!(
                "cannot write GC root anchor {}: {error}",
                file.display()
            )));
        }
        let output = self
            .run_nix_store(&["--add".into(), file.display().to_string()])
            .await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let stdout = output?;
        let anchor = stdout
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or_default()
            .to_string();
        validate_nix_store_path(&anchor)?;
        Ok(anchor)
    }

    fn validate_link_label(label: &str) -> Result<(), StorePathError> {
        if label.is_empty()
            || label.len() > 180
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(StorePathError::GcRoot(
                "GC root link label must be a bounded token".into(),
            ));
        }
        Ok(())
    }

    /// Registers a GC-root link `dir/<label>.root` pointing at `store_path`.
    pub async fn register_link_in(
        &self,
        dir: &Path,
        label: &str,
        store_path: &str,
        anchor: Option<&str>,
    ) -> Result<String, StorePathError> {
        validate_nix_store_path(store_path)?;
        Self::validate_link_label(label)?;
        ensure_shared_dir(dir).map_err(|error| {
            StorePathError::GcRoot(format!(
                "cannot create GC root directory {}: {error}",
                dir.display()
            ))
        })?;
        let link = dir.join(format!("{label}.root"));
        match tokio::fs::remove_file(&link).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(StorePathError::GcRoot(format!(
                    "cannot replace GC root {}: {error}",
                    link.display()
                )))
            }
        }
        let realise_target = if store_path.ends_with(".drv") {
            match anchor {
                Some(candidate)
                    if !candidate.ends_with(".drv")
                        && self.store_path_is_valid(candidate).await? =>
                {
                    candidate.to_string()
                }
                _ => self.create_gc_root_anchor().await?,
            }
        } else {
            store_path.to_string()
        };
        self.run_nix_store(&[
            "--add-root".into(),
            link.display().to_string(),
            "-r".into(),
            realise_target.clone(),
        ])
        .await?;
        if realise_target != store_path {
            let seq = GC_ROOT_ANCHOR_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp = dir.join(format!(".{label}-{}-{seq}.tmp", std::process::id()));
            let _ = tokio::fs::remove_file(&temp).await;
            tokio::fs::symlink(store_path, &temp)
                .await
                .map_err(|error| {
                    StorePathError::GcRoot(format!(
                        "cannot create GC root symlink {}: {error}",
                        temp.display()
                    ))
                })?;
            if let Err(error) = tokio::fs::rename(&temp, &link).await {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(StorePathError::GcRoot(format!(
                    "cannot repoint GC root {}: {error}",
                    link.display()
                )));
            }
        }
        Ok(link.display().to_string())
    }

    /// Removes a root link strictly inside `dir`.
    pub async fn release_link_in(&self, dir: &Path, link: &str) -> Result<(), StorePathError> {
        let path = PathBuf::from(link);
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(StorePathError::GcRoot(
                "GC root link path has no file name".into(),
            ));
        };
        if !file_name.ends_with(".root") || file_name.contains("..") || path.parent() != Some(dir) {
            return Err(StorePathError::GcRoot(format!(
                "GC root link `{link}` is outside the configured root directory"
            )));
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorePathError::GcRoot(format!(
                "cannot release GC root {}: {error}",
                path.display()
            ))),
        }
    }

    /// Removes `.root` links (and stale anchor dirs) in `dir`. With a TTL
    /// configured, links owned by a dead process are removed immediately and
    /// links owned by a live process are left alone so concurrent runtime
    /// opens never delete in-flight exports/imports.
    pub async fn cleanup_dir(
        &self,
        dir: &Path,
        older_than: Option<Duration>,
    ) -> Result<u64, StorePathError> {
        if !dir.exists() {
            return Ok(0);
        }
        let cutoff = older_than.map(|age| SystemTime::now().checked_sub(age));
        let mut entries = tokio::fs::read_dir(dir).await.map_err(|error| {
            StorePathError::GcRoot(format!(
                "cannot scan GC root directory {}: {error}",
                dir.display()
            ))
        })?;
        let mut removed = 0u64;
        while let Some(entry) = entries.next_entry().await.map_err(|error| {
            StorePathError::GcRoot(format!("cannot scan GC root entries: {error}"))
        })? {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_root_link = name.ends_with(".root");
            let is_anchor = name.starts_with(".anchor-");
            if !is_root_link && !is_anchor {
                continue;
            }
            let owner_pid = name
                .split('-')
                .find_map(|token| {
                    token
                        .strip_prefix('p')
                        .or_else(|| {
                            token
                                .strip_prefix('.')
                                .and_then(|rest| rest.strip_prefix("anchor-p"))
                        })
                        .and_then(|value| value.parse::<u32>().ok())
                })
                .or_else(|| {
                    name.strip_prefix(".anchor-")
                        .and_then(|rest| rest.split('-').next())
                        .and_then(|value| value.parse::<u32>().ok())
                });
            if let Some(cutoff) = cutoff {
                let mut aged_out = false;
                if let Some(pid) = owner_pid {
                    if !gc_process_is_alive(pid) {
                        aged_out = true;
                    }
                } else {
                    let modified = entry
                        .metadata()
                        .await
                        .ok()
                        .and_then(|metadata| metadata.modified().ok());
                    if let (Some(modified), Some(cutoff)) = (modified, cutoff) {
                        aged_out = modified <= cutoff;
                    }
                }
                if !aged_out {
                    continue;
                }
            }
            let remove_result = if is_anchor && path.is_dir() {
                tokio::fs::remove_dir_all(&path).await
            } else {
                tokio::fs::remove_file(&path).await
            };
            match remove_result {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(StorePathError::GcRoot(format!(
                        "cannot remove stale GC root {}: {error}",
                        path.display()
                    )))
                }
            }
        }
        Ok(removed)
    }

    /// Registers a persistent root link under `roots_dir`.
    pub async fn register_persistent_root_in(
        &self,
        dir: &Path,
        store_path: &str,
        anchor: Option<&str>,
    ) -> Result<String, StorePathError> {
        let label = path_hash_key(store_path)?;
        self.register_link_in(dir, &label, store_path, anchor).await
    }

    fn lease_id() -> String {
        Uuid::new_v4().to_string()
    }
}

fn lease_owner_key(owner: &str) -> Result<String, StorePathError> {
    if owner.is_empty()
        || owner.len() > 128
        || owner.trim() != owner
        || owner
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(StorePathError::Invalid(
            "GC root lease owner must be a bounded token without whitespace".into(),
        ));
    }
    let digest = Sha256::digest(owner.as_bytes());
    let mut out = String::with_capacity(16);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest.iter().take(8) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

#[async_trait]
impl StorePathGcLeasePort for LocalStorePathGcRoots {
    async fn register_export_lease(
        &self,
        store_path: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        let path_key = path_hash_key(store_path)?;
        let label = format!(
            "lease-export-p{}-{}-{}",
            std::process::id(),
            &path_key[..16],
            Uuid::new_v4()
        );
        let link = self
            .register_link_in(&self.leases_dir, &label, store_path, None)
            .await?;
        Ok(StorePathGcLease {
            lease_id: Self::lease_id(),
            kind: StorePathLeaseKind::Export,
            entries: vec![StorePathGcLeaseEntry {
                store_path: store_path.to_string(),
                root_link: link,
            }],
        })
    }

    async fn register_import_lease(
        &self,
        store_paths: &[String],
        owner: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        if store_paths.is_empty() {
            return Err(StorePathError::Invalid(
                "import GC-root lease requires at least one store path".into(),
            ));
        }
        let owner_key = lease_owner_key(owner)?;
        let mut sorted: Vec<String> = store_paths.to_vec();
        sorted.sort();
        sorted.dedup();
        let lease_id = Self::lease_id();
        let anchor = sorted.iter().find(|path| !path.ends_with(".drv")).cloned();
        let mut entries = Vec::with_capacity(sorted.len());
        for (index, store_path) in sorted.iter().enumerate() {
            let path_key = path_hash_key(store_path)?;
            let label = format!(
                "lease-import-p{}-{owner_key}-{}-{index}-{}",
                std::process::id(),
                &path_key[..16],
                Uuid::new_v4()
            );
            match self
                .register_link_in(&self.leases_dir, &label, store_path, anchor.as_deref())
                .await
            {
                Ok(link) => entries.push(StorePathGcLeaseEntry {
                    store_path: store_path.clone(),
                    root_link: link,
                }),
                Err(error) => {
                    for entry in &entries {
                        let _ = self
                            .release_link_in(&self.leases_dir, &entry.root_link)
                            .await;
                    }
                    return Err(error);
                }
            }
        }
        Ok(StorePathGcLease {
            lease_id,
            kind: StorePathLeaseKind::Import,
            entries,
        })
    }

    async fn release_lease(&self, lease: &StorePathGcLease) -> Result<(), StorePathError> {
        for entry in &lease.entries {
            validate_nix_store_path(&entry.store_path)?;
            self.release_link_in(&self.leases_dir, &entry.root_link)
                .await?;
        }
        Ok(())
    }

    async fn register_persistent_root(&self, root: &str) -> Result<String, StorePathError> {
        self.register_persistent_root_in(&self.roots_dir, root, None)
            .await
    }

    async fn cleanup_stale_leases(&self) -> Result<u64, StorePathError> {
        let older_than = if self.stale_lease_ttl_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.stale_lease_ttl_secs))
        };
        self.cleanup_dir(&self.leases_dir, older_than).await
    }
}

/// Validates a persistent root path format for tests/callers.
pub fn persistent_root_filename(root: &str) -> Result<String, StorePathError> {
    Ok(format!("{}.root", path_hash_key(root)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_owner_keys_are_bounded() {
        assert!(LocalStorePathGcRoots::validate_link_label("lease-abc_1").is_ok());
        assert!(LocalStorePathGcRoots::validate_link_label("../escape").is_err());
        let owner = lease_owner_key("campaign:step").unwrap();
        assert_eq!(owner.len(), 16);
        assert!(lease_owner_key("bad owner").is_err());
        let filename =
            persistent_root_filename("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root").unwrap();
        assert_eq!(filename.len(), 64 + 5);
    }
}
