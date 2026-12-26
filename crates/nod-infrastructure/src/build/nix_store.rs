//! Local Nix store adapter used by the distributed build runtime for store
//! path validity/presence, free-space probes, NAR digest lookup and GC-root
//! leases. Core closure distribution uses the shared store-path adapters.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::process::Command;

use nod_domain::errors::NodError;
use nod_domain::ports::artifact::{GcRootLease, GcRootLeaseEntry, GcRootLeasePort};
use nod_domain::store_path::validate_nix_store_path;

/// Local Nix store adapter for build worker presence/GC-root operations.
#[derive(Debug, Clone)]
pub struct LocalNixStoreAdapter {
    store_root: Option<PathBuf>,
    gc_roots_dir: PathBuf,
    free_space_override: Option<u64>,
}

impl LocalNixStoreAdapter {
    /// Creates an adapter for the system store (`store_root = None`) or a
    /// custom local store root passed as `--store`.
    pub fn new(store_root: Option<PathBuf>, gc_roots_dir: impl Into<PathBuf>) -> Self {
        Self {
            store_root,
            gc_roots_dir: gc_roots_dir.into(),
            free_space_override: None,
        }
    }

    /// Overrides reported free space (test hook for disk-full preflight).
    pub fn with_free_space_override(mut self, bytes: u64) -> Self {
        self.free_space_override = Some(bytes);
        self
    }

    /// The custom store root, when configured (`--store <root>`).
    pub(crate) fn store_root_path(&self) -> Option<&Path> {
        self.store_root.as_deref()
    }

    fn nix_store_global_args(&self) -> Vec<String> {
        match &self.store_root {
            Some(root) => vec!["--store".into(), root.display().to_string()],
            None => Vec::new(),
        }
    }

    async fn run_nix_store(&self, operation_args: &[String]) -> Result<String, NodError> {
        let mut command = Command::new("nix-store");
        for arg in self.nix_store_global_args() {
            command.arg(arg);
        }
        command.args(operation_args);
        command.kill_on_drop(true);
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = command.output().await.map_err(|error| {
            NodError::artifact("artifact.nix", format!("cannot launch nix-store: {error}"))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(NodError::artifact(
                "build.store",
                format!("nix-store {} failed: {stderr}", operation_args.join(" ")),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Returns the local NAR hash (`sha256-<base64>`) for `root`, when path
    /// metadata is present in the local store.
    pub(crate) async fn query_nar_hash(&self, root: &str) -> Result<Option<String>, NodError> {
        validate_nix_store_path(root)
            .map_err(|error| NodError::artifact("artifact.invalid", error.to_string()))?;
        let mut args = vec!["path-info".to_string(), "--json".into()];
        if let Some(store_root) = &self.store_root {
            args.push("--store".into());
            args.push(store_root.display().to_string());
        }
        args.push(root.to_string());
        let output = Command::new("nix")
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                NodError::artifact("artifact.nix", format!("cannot launch nix: {error}"))
            })?;
        if !output.status.success() {
            return Ok(None);
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
            NodError::artifact(
                "artifact.nix",
                format!("cannot parse nix path-info output: {error}"),
            )
        })?;
        Ok(path_info_nar_hash(&value, root))
    }

    async fn store_path_is_valid(&self, path: &str) -> Result<bool, NodError> {
        let stdout = self
            .run_nix_store(&[
                "--check-validity".into(),
                "--print-invalid".into(),
                path.to_string(),
            ])
            .await?;
        Ok(!stdout.lines().any(|line| line.trim() == path))
    }

    async fn create_gc_root_anchor(&self) -> Result<String, NodError> {
        let seq = GC_ROOT_ANCHOR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .gc_roots_dir
            .join(format!(".anchor-{}-{seq}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.map_err(|error| {
            NodError::artifact(
                "artifact.gc_root",
                format!(
                    "cannot create GC root anchor directory {}: {error}",
                    dir.display()
                ),
            )
        })?;
        let file = dir.join("nod-gc-root-anchor");
        let write_result = tokio::fs::write(&file, b"nod-gc-root-anchor\n").await;
        if let Err(error) = write_result {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(NodError::artifact(
                "artifact.gc_root",
                format!("cannot write GC root anchor {}: {error}", file.display()),
            ));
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
        validate_nix_store_path(&anchor)
            .map_err(|error| NodError::artifact("artifact.gc_root", error.to_string()))?;
        Ok(anchor)
    }

    async fn register_gc_root_with_anchor(
        &self,
        root: &str,
        label: &str,
        anchor: Option<&str>,
    ) -> Result<String, NodError> {
        validate_nix_store_path(root)
            .map_err(|error| NodError::artifact("artifact.gc_root", error.to_string()))?;
        if !self.store_path_is_valid(root).await? {
            return Err(NodError::artifact(
                "artifact.gc_root",
                format!("cannot register GC root for invalid store path `{root}`"),
            ));
        }
        tokio::fs::create_dir_all(&self.gc_roots_dir)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.gc_root",
                    format!(
                        "cannot create GC root directory {}: {error}",
                        self.gc_roots_dir.display()
                    ),
                )
            })?;
        let link = self.gc_roots_dir.join(format!("{label}.root"));
        match tokio::fs::remove_file(&link).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(NodError::artifact(
                    "artifact.gc_root",
                    format!("cannot replace GC root {}: {error}", link.display()),
                ))
            }
        }
        let realise_target = if root.ends_with(".drv") {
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
            root.to_string()
        };
        self.run_nix_store(&[
            "--add-root".into(),
            link.display().to_string(),
            "-r".into(),
            realise_target.clone(),
        ])
        .await
        .map_err(|error| match error {
            NodError::Artifact { detail, .. } => NodError::artifact("artifact.gc_root", detail),
            other => other,
        })?;
        if realise_target != root {
            let seq = GC_ROOT_ANCHOR_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp = self
                .gc_roots_dir
                .join(format!(".{label}-{}-{seq}.tmp", std::process::id()));
            let _ = tokio::fs::remove_file(&temp).await;
            tokio::fs::symlink(root, &temp).await.map_err(|error| {
                NodError::artifact(
                    "artifact.gc_root",
                    format!("cannot create GC root symlink {}: {error}", temp.display()),
                )
            })?;
            if let Err(error) = tokio::fs::rename(&temp, &link).await {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(NodError::artifact(
                    "artifact.gc_root",
                    format!("cannot repoint GC root {}: {error}", link.display()),
                ));
            }
        }
        Ok(link.display().to_string())
    }

    /// Whether a store path is already present in the local store.
    pub async fn has_store_path(&self, path: &str) -> Result<bool, NodError> {
        validate_nix_store_path(path)
            .map_err(|error| NodError::artifact("artifact.invalid", error.to_string()))?;
        let mut args = vec!["path-info".to_string(), "--json".into()];
        if let Some(store_root) = &self.store_root {
            args.push("--store".into());
            args.push(store_root.display().to_string());
        }
        args.push(path.to_string());
        let output = Command::new("nix")
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                NodError::artifact("artifact.nix", format!("cannot launch nix: {error}"))
            })?;
        if !output.status.success() {
            return Ok(false);
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
            NodError::artifact(
                "artifact.nix",
                format!("cannot parse nix path-info output: {error}"),
            )
        })?;
        Ok(path_info_contains(&value, path))
    }

    /// Free bytes available on the store filesystem.
    pub async fn available_bytes(&self) -> Result<u64, NodError> {
        if let Some(bytes) = self.free_space_override {
            return Ok(bytes);
        }
        let path = self
            .store_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/nix/store"));
        let probe = if path.exists() {
            path
        } else {
            path.parent().unwrap_or(Path::new("/")).to_path_buf()
        };
        statvfs_available(&probe)
    }

    fn validate_lease_link(&self, link: &str) -> Result<PathBuf, NodError> {
        let path = PathBuf::from(link);
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(NodError::artifact(
                "artifact.gc_root",
                "GC root link path has no file name",
            ));
        };
        if !file_name.ends_with(".root") || file_name.contains("..") {
            return Err(NodError::artifact(
                "artifact.gc_root",
                "GC root link must be a .root file under the configured GC root directory",
            ));
        }
        if path.parent() != Some(self.gc_roots_dir.as_path()) {
            return Err(NodError::artifact(
                "artifact.gc_root",
                format!(
                    "GC root link `{}` is outside the configured GC root directory {}",
                    path.display(),
                    self.gc_roots_dir.display()
                ),
            ));
        }
        Ok(path)
    }
}

static GC_ROOT_ANCHOR_SEQ: AtomicU64 = AtomicU64::new(0);

fn path_info_contains(value: &serde_json::Value, path: &str) -> bool {
    if let Some(entries) = value.as_array() {
        return entries.iter().any(|entry| {
            entry.get("path").and_then(serde_json::Value::as_str) == Some(path)
                && entry.get("valid").and_then(serde_json::Value::as_bool) != Some(false)
        });
    }
    if let Some(object) = value.as_object() {
        if let Some(info) = object.get("info").and_then(serde_json::Value::as_object) {
            let store_dir = object
                .get("storeDir")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("/nix/store")
                .trim_end_matches('/');
            let basename = path.strip_prefix(&format!("{store_dir}/")).unwrap_or(path);
            return info.get(basename).is_some_and(|entry| !entry.is_null());
        }
        return object.get(path).is_some_and(|entry| !entry.is_null());
    }
    false
}

fn path_info_entry<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let store_dir = value
        .get("storeDir")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("/nix/store")
        .trim_end_matches('/');
    let normalize = |raw: &str| {
        if raw.starts_with('/') {
            raw.to_string()
        } else {
            format!("{store_dir}/{raw}")
        }
    };
    if let Some(entries) = value.as_array() {
        for entry in entries {
            if let Some(raw) = entry.get("path").and_then(serde_json::Value::as_str) {
                if normalize(raw) == path {
                    return Some(entry);
                }
            }
        }
        return None;
    }
    let object = value.as_object()?;
    if let Some(info) = object.get("info").and_then(serde_json::Value::as_object) {
        let basename = path.strip_prefix(&format!("{store_dir}/")).unwrap_or(path);
        return info.get(basename);
    }
    object.get(path)
}

fn path_info_nar_hash(value: &serde_json::Value, path: &str) -> Option<String> {
    path_info_entry(value, path)
        .and_then(|entry| entry.get("narHash"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

fn validate_gc_lease_id(lease_id: &str) -> Result<(), NodError> {
    if lease_id.trim().is_empty()
        || lease_id.trim() != lease_id
        || lease_id.len() > 128
        || lease_id
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\' | '\0'))
    {
        return Err(NodError::artifact(
            "artifact.gc_root",
            "GC root lease_id must be 1..=128 trimmed characters without path separators or control characters",
        ));
    }
    Ok(())
}

fn gc_root_lease_label(lease_id: &str, index: usize, store_path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(lease_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(store_path.as_bytes());
    hasher.update(index.to_le_bytes());
    let digest = hasher.finalize();
    let prefix: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("lease-{prefix}-{index}")
}

#[async_trait]
impl GcRootLeasePort for LocalNixStoreAdapter {
    async fn acquire_gc_root_lease(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError> {
        validate_gc_lease_id(lease_id)?;
        if store_paths.is_empty() {
            return Err(NodError::artifact(
                "artifact.gc_root",
                "GC root lease requires at least one store path",
            ));
        }
        let mut sorted_paths = store_paths.to_vec();
        sorted_paths.sort();
        sorted_paths.dedup();
        for path in &sorted_paths {
            validate_nix_store_path(path)
                .map_err(|error| NodError::artifact("artifact.gc_root", error.to_string()))?;
        }
        for path in &sorted_paths {
            if !self.store_path_is_valid(path).await? {
                return Err(NodError::artifact(
                    "artifact.gc_root",
                    format!(
                        "GC root lease requires valid local store paths; `{path}` is not valid"
                    ),
                ));
            }
        }
        tokio::fs::create_dir_all(&self.gc_roots_dir)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.gc_root",
                    format!(
                        "cannot create GC root directory {}: {error}",
                        self.gc_roots_dir.display()
                    ),
                )
            })?;
        let anchor = sorted_paths
            .iter()
            .find(|path| !path.ends_with(".drv"))
            .cloned();
        let mut entries = Vec::with_capacity(sorted_paths.len());
        for (index, store_path) in sorted_paths.iter().enumerate() {
            let label = gc_root_lease_label(lease_id, index, store_path);
            match self
                .register_gc_root_with_anchor(store_path, &label, anchor.as_deref())
                .await
            {
                Ok(root_link) => entries.push(GcRootLeaseEntry {
                    store_path: store_path.clone(),
                    root_link,
                }),
                Err(error) => {
                    for entry in &entries {
                        let _ = tokio::fs::remove_file(&entry.root_link).await;
                    }
                    return Err(error);
                }
            }
        }
        let lease = GcRootLease {
            lease_id: lease_id.to_string(),
            entries,
        };
        lease.validate()?;
        Ok(lease)
    }

    async fn release_gc_root_lease(&self, lease: &GcRootLease) -> Result<(), NodError> {
        lease.validate()?;
        for entry in &lease.entries {
            let link = self.validate_lease_link(&entry.root_link)?;
            match tokio::fs::remove_file(&link).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::artifact(
                        "artifact.gc_root",
                        format!("cannot remove GC root link {}: {error}", link.display()),
                    ))
                }
            }
        }
        Ok(())
    }

    async fn has_gc_root_lease(&self, lease: &GcRootLease) -> Result<bool, NodError> {
        lease.validate()?;
        for entry in &lease.entries {
            let link = self.validate_lease_link(&entry.root_link)?;
            match tokio::fs::symlink_metadata(&link).await {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => {
                    return Err(NodError::artifact(
                        "artifact.gc_root",
                        format!("cannot inspect GC root link {}: {error}", link.display()),
                    ))
                }
            }
        }
        Ok(true)
    }
}

fn statvfs_available(path: &Path) -> Result<u64, NodError> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| NodError::artifact("artifact.io", "store path contains NUL bytes"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if result != 0 {
        return Err(NodError::artifact(
            "artifact.io",
            format!(
                "cannot stat filesystem for {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ),
        ));
    }
    let fragment = stat.f_frsize as u64;
    let blocks = stat.f_bavail as u64;
    Ok(fragment.saturating_mul(blocks))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
    const ROOT: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
    const NAR_HASH: &str = "sha256-HDfQGvQL4ugGkd48w99EN3ppmvuxfGjwgJZLL9Bx/BM=";

    #[test]
    fn path_info_nar_hash_parses_array_map_and_v2_shapes() {
        let array = serde_json::json!([{"path": ROOT, "narHash": NAR_HASH}]);
        let map = serde_json::json!({ROOT: {"narHash": NAR_HASH}});
        let basename = ROOT.strip_prefix("/nix/store/").unwrap();
        let v2 = serde_json::json!({
            "version": 2,
            "storeDir": "/nix/store",
            "info": {basename: {"narHash": NAR_HASH}}
        });
        assert_eq!(path_info_nar_hash(&array, ROOT).as_deref(), Some(NAR_HASH));
        assert_eq!(path_info_nar_hash(&map, ROOT).as_deref(), Some(NAR_HASH));
        assert_eq!(path_info_nar_hash(&v2, ROOT).as_deref(), Some(NAR_HASH));
        assert_eq!(path_info_nar_hash(&v2, BASE), None);
    }

    #[test]
    fn path_info_contains_handles_missing_and_present_shapes() {
        let array_present = serde_json::json!([{"path": ROOT, "valid": true}]);
        let array_missing = serde_json::json!([{"path": ROOT, "valid": false}]);
        let map_present = serde_json::json!({ROOT: {"narSize": 120}});
        let map_missing = serde_json::json!({ROOT: null});
        assert!(path_info_contains(&array_present, ROOT));
        assert!(!path_info_contains(&array_missing, ROOT));
        assert!(path_info_contains(&map_present, ROOT));
        assert!(!path_info_contains(&map_missing, ROOT));
    }

    #[tokio::test]
    async fn gc_root_lease_validates_ids_paths_and_link_locations() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = LocalNixStoreAdapter::new(None, dir.path().join("gcroots"));
        let valid_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-out".to_string();
        assert!(adapter
            .acquire_gc_root_lease("../escape", std::slice::from_ref(&valid_path))
            .await
            .is_err());
        assert!(adapter.acquire_gc_root_lease("lease", &[]).await.is_err());
        let lease = GcRootLease {
            lease_id: "lease".into(),
            entries: vec![GcRootLeaseEntry {
                store_path: valid_path,
                root_link: "/etc/passwd".into(),
            }],
        };
        assert!(adapter.release_gc_root_lease(&lease).await.is_err());
        assert!(adapter.has_gc_root_lease(&lease).await.is_err());
    }
}
