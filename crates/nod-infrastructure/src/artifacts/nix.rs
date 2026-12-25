//! Local Nix store export/import adapter for artifact transfer.
//!
//! Export writes a canonical Nix export stream (NAR + registration metadata)
//! path by path so huge closures never hit `ARG_MAX`. Import parses and
//! verifies the complete stream against the signed manifest metadata before
//! invoking `nix-store --import`, then verifies closure completeness and adds
//! a GC root. NAR parsing rejects path traversal and malformed archives; Nix
//! itself remains the final safe store importer.

use std::collections::BTreeSet;
use std::io::{BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use nod_domain::artifact::{
    decode_nix_sha256, ensure_disk_space, required_import_space, validate_nix_metadata,
    validate_nix_store_path, ArtifactError, ArtifactImportReport, ArtifactLimits, ArtifactManifest,
    ArtifactNixMetadata, ArtifactNixPath, ArtifactProgress, ArtifactProgressCallback,
    ArtifactTrustPolicy,
};
use nod_domain::errors::NodError;
use nod_domain::ports::artifact::{GcRootLease, GcRootLeaseEntry, GcRootLeasePort, NixStorePort};

/// Local Nix CLI store adapter.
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

    async fn run_nix(&self, args: &[String]) -> Result<String, NodError> {
        let output = Command::new("nix")
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                NodError::artifact("artifact.nix", format!("cannot launch nix: {error}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(NodError::artifact(
                "artifact.nix",
                format!("nix {} failed: {}", args.join(" "), stderr.trim()),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub(crate) async fn query_path_info(
        &self,
        root: &str,
    ) -> Result<ArtifactNixMetadata, NodError> {
        let mut args = vec![
            "path-info".to_string(),
            "--json".into(),
            "--sigs".into(),
            "--recursive".into(),
        ];
        if let Some(store_root) = &self.store_root {
            args.push("--store".into());
            args.push(store_root.display().to_string());
        }
        args.push(root.to_string());
        let stdout = self.run_nix(&args).await?;
        parse_path_info(&stdout, root)
    }

    async fn run_nix_store(
        &self,
        operation_args: &[String],
        stdin_file: Option<PathBuf>,
    ) -> Result<String, NodError> {
        let mut command = Command::new("nix-store");
        for arg in self.nix_store_global_args() {
            command.arg(arg);
        }
        command.args(operation_args);
        command.kill_on_drop(true);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(path) = stdin_file {
            let file = tokio::fs::File::open(&path).await.map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!("cannot open payload {}: {error}", path.display()),
                )
            })?;
            let std_file = file.into_std().await;
            command.stdin(Stdio::from(std_file));
        } else {
            command.stdin(Stdio::null());
        }
        let child = command.spawn().map_err(|error| {
            NodError::artifact("artifact.nix", format!("cannot launch nix-store: {error}"))
        })?;
        let output = child.wait_with_output().await.map_err(|error| {
            NodError::artifact(
                "artifact.nix",
                format!("cannot wait for nix-store: {error}"),
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let lower = stderr.to_ascii_lowercase();
            let code = if lower.contains("database") || lower.contains("lock") {
                "artifact.store_db"
            } else if lower.contains("permission denied") || lower.contains("read-only") {
                "artifact.store_permissions"
            } else {
                "artifact.import"
            };
            return Err(NodError::artifact(
                code,
                format!("nix-store {} failed: {stderr}", operation_args.join(" ")),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    async fn query_requisites(&self, root: &str) -> Result<Vec<String>, NodError> {
        let stdout = self
            .run_nix_store(
                &["--query".into(), "--requisites".into(), root.into()],
                None,
            )
            .await?;
        let mut paths: Vec<String> = stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Queries whether `path` is already valid in the local store without
    /// building or substituting it.
    async fn store_path_is_valid(&self, path: &str) -> Result<bool, NodError> {
        let stdout = self
            .run_nix_store(
                &[
                    "--check-validity".into(),
                    "--print-invalid".into(),
                    path.to_string(),
                ],
                None,
            )
            .await?;
        Ok(!stdout.lines().any(|line| line.trim() == path))
    }

    /// Creates a tiny valid non-derivation store path used only as the target
    /// of `nix-store --add-root` when rooting a `.drv` path without realising
    /// (and therefore building) that derivation.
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
            .run_nix_store(&["--add".into(), file.display().to_string()], None)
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

    async fn register_gc_root(&self, root: &str, label: &str) -> Result<String, NodError> {
        self.register_gc_root_with_anchor(root, label, None).await
    }

    async fn register_gc_root_with_anchor(
        &self,
        root: &str,
        label: &str,
        anchor: Option<&str>,
    ) -> Result<String, NodError> {
        validate_nix_store_path(root)?;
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
        // Remove a stale root link if it exists; `--add-root` will recreate it.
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
        // `nix-store --add-root ... --realise` realises derivations, so
        // passing a `.drv` path would build it locally. Root derivation paths
        // through an already-valid non-derivation anchor and then repoint the
        // root link at the derivation; Nix's indirect GC root refers to the
        // link path and follows the repointed symlink.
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
        self.run_nix_store(
            &[
                "--add-root".into(),
                link.display().to_string(),
                "-r".into(),
                realise_target.clone(),
            ],
            None,
        )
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
}

static GC_ROOT_ANCHOR_SEQ: AtomicU64 = AtomicU64::new(0);

fn normalize_store_path(raw: &str, store_dir: &str) -> String {
    if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("{}/{}", store_dir.trim_end_matches('/'), raw)
    }
}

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

fn parse_path_info(raw: &str, root: &str) -> Result<ArtifactNixMetadata, NodError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        NodError::artifact(
            "artifact.nix",
            format!("cannot parse nix path-info output: {error}"),
        )
    })?;
    let store_dir = value
        .get("storeDir")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("/nix/store")
        .trim_end_matches('/')
        .to_string();
    let mut entries: Vec<(&str, &serde_json::Value)> = Vec::new();
    if let Some(array) = value.as_array() {
        // Lix and older Nix: an array of objects carrying a full `path`.
        for entry in array {
            let path = entry
                .get("path")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    NodError::artifact("artifact.nix", "path-info entry missing path")
                })?;
            entries.push((path, entry));
        }
    } else if let Some(object) = value.as_object() {
        if let Some(info) = object.get("info").and_then(serde_json::Value::as_object) {
            // Nix 2.33+ format 2: `info` maps store-path base names to info.
            for (key, entry) in info {
                entries.push((key.as_str(), entry));
            }
        } else {
            // Nix 2.33+ format 1: a map keyed by full store path.
            for (key, entry) in object {
                if key.starts_with('/') {
                    entries.push((key.as_str(), entry));
                }
            }
        }
    } else {
        return Err(NodError::artifact(
            "artifact.nix",
            "nix path-info output is not a JSON array or object",
        ));
    }
    let mut paths = Vec::with_capacity(entries.len());
    for (raw_path, entry) in entries {
        let path = normalize_store_path(raw_path, &store_dir);
        validate_nix_store_path(&path)?;
        let mut references: Vec<String> = entry
            .get("references")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(|reference| normalize_store_path(reference, &store_dir))
                    .collect()
            })
            .unwrap_or_default();
        references.sort();
        references.dedup();
        let deriver = entry
            .get("deriver")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty() && *value != "unknown-deriver")
            .map(|value| normalize_store_path(value, &store_dir));
        let nar_hash = entry
            .get("narHash")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let nar_size = entry.get("narSize").and_then(serde_json::Value::as_u64);
        let mut signatures: Vec<String> = entry
            .get("signatures")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        signatures.sort();
        signatures.dedup();
        let content_addressed = entry.get("ca").is_some_and(|value| !value.is_null());
        paths.push(ArtifactNixPath {
            path,
            references,
            deriver,
            nar_hash,
            nar_size,
            signatures,
            content_addressed,
        });
    }
    paths.sort_by(|left, right| left.path.cmp(&right.path));
    let metadata = ArtifactNixMetadata {
        root: root.to_string(),
        paths,
    };
    Ok(metadata)
}

fn emit(progress: &Option<ArtifactProgressCallback>, event: ArtifactProgress) {
    if let Some(callback) = progress {
        callback(event);
    }
}

/// Orders closure paths so references precede referring paths, which
/// `nix-store --import` requires.
fn export_order(paths: &[ArtifactNixPath]) -> Vec<&ArtifactNixPath> {
    let by_path: std::collections::BTreeMap<&str, &ArtifactNixPath> = paths
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let mut remaining_refs: std::collections::BTreeMap<&str, usize> = paths
        .iter()
        .map(|entry| {
            let count = entry
                .references
                .iter()
                .filter(|reference| {
                    reference.as_str() != entry.path.as_str()
                        && by_path.contains_key(reference.as_str())
                })
                .count();
            (entry.path.as_str(), count)
        })
        .collect();
    let mut dependents: std::collections::BTreeMap<&str, Vec<&str>> =
        std::collections::BTreeMap::new();
    for entry in paths {
        for reference in &entry.references {
            if reference != &entry.path && by_path.contains_key(reference.as_str()) {
                dependents
                    .entry(reference.as_str())
                    .or_default()
                    .push(entry.path.as_str());
            }
        }
    }
    let mut ready: std::collections::BTreeSet<&str> = remaining_refs
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(path, _)| *path)
        .collect();
    let mut ordered = Vec::with_capacity(paths.len());
    let mut placed: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    while let Some(path) = ready.iter().next().copied() {
        ready.remove(path);
        if !placed.insert(path) {
            continue;
        }
        if let Some(entry) = by_path.get(path) {
            ordered.push(*entry);
        }
        if let Some(children) = dependents.get(path) {
            for child in children {
                if let Some(count) = remaining_refs.get_mut(*child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 && !placed.contains(*child) {
                        ready.insert(*child);
                    }
                }
            }
        }
    }
    // Reference cycles (or malformed metadata) fall back to deterministic
    // sorted order; Nix itself remains the final validator on import.
    for entry in paths {
        if !placed.contains(entry.path.as_str()) {
            ordered.push(entry);
        }
    }
    ordered
}

async fn write_u64(file: &mut tokio::fs::File, value: u64) -> Result<(), NodError> {
    file.write_all(&value.to_le_bytes()).await.map_err(|error| {
        NodError::artifact(
            "artifact.io",
            format!("cannot write export stream: {error}"),
        )
    })
}

async fn write_string(file: &mut tokio::fs::File, value: &str) -> Result<(), NodError> {
    let bytes = value.as_bytes();
    write_u64(file, bytes.len() as u64).await?;
    file.write_all(bytes).await.map_err(|error| {
        NodError::artifact(
            "artifact.io",
            format!("cannot write export stream: {error}"),
        )
    })?;
    let padding = (8 - (bytes.len() % 8)) % 8;
    if padding > 0 {
        file.write_all(&vec![0u8; padding]).await.map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("cannot write export stream: {error}"),
            )
        })?;
    }
    Ok(())
}

#[async_trait]
impl NixStorePort for LocalNixStoreAdapter {
    async fn export_closure(
        &self,
        root: &str,
        destination: &Path,
        limits: &ArtifactLimits,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactNixMetadata, NodError> {
        validate_nix_store_path(root)?;
        let metadata = self.query_path_info(root).await?;
        validate_nix_metadata(&metadata, limits)?;
        if metadata.path(root).is_none() {
            return Err(ArtifactError::ClosureIncomplete(format!(
                "root `{root}` is missing from queried closure"
            ))
            .into());
        }
        let mut output = tokio::fs::File::create(destination)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!(
                        "cannot create export payload {}: {error}",
                        destination.display()
                    ),
                )
            })?;
        let total_paths = metadata.paths.len() as u32;
        let mut bytes_done = 0u64;
        let ordered = export_order(&metadata.paths);
        for (index, entry) in ordered.iter().enumerate() {
            emit(
                &progress,
                ArtifactProgress {
                    phase: "export".into(),
                    chunk_index: None,
                    chunks_total: total_paths,
                    bytes_done,
                    bytes_total: 0,
                    message: Some(entry.path.clone()),
                },
            );
            let mut command = Command::new("nix");
            command.arg("store").arg("dump-path");
            if let Some(store_root) = &self.store_root {
                command.arg("--store").arg(store_root);
            }
            command.arg(&entry.path);
            command.kill_on_drop(true);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            let mut child = command.spawn().map_err(|error| {
                NodError::artifact(
                    "artifact.nix",
                    format!("cannot launch nix dump-path: {error}"),
                )
            })?;
            let mut stdout = child.stdout.take().ok_or_else(|| {
                NodError::artifact("artifact.nix", "nix dump-path did not expose stdout")
            })?;
            let mut stderr = child.stderr.take().ok_or_else(|| {
                NodError::artifact("artifact.nix", "nix dump-path did not expose stderr")
            })?;
            let stderr_task = tokio::spawn(async move {
                let mut buffer = Vec::new();
                let _ = stderr.read_to_end(&mut buffer).await;
                buffer
            });
            write_u64(&mut output, 1).await?;
            let mut hasher = Sha256::new();
            let mut nar_size = 0u64;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = stdout.read(&mut buffer).await.map_err(|error| {
                    NodError::artifact(
                        "artifact.io",
                        format!("cannot read nix dump-path output: {error}"),
                    )
                })?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                nar_size += read as u64;
                output.write_all(&buffer[..read]).await.map_err(|error| {
                    NodError::artifact(
                        "artifact.io",
                        format!("cannot write export stream: {error}"),
                    )
                })?;
            }
            let status = child.wait().await.map_err(|error| {
                NodError::artifact(
                    "artifact.nix",
                    format!("nix dump-path wait failed: {error}"),
                )
            })?;
            let stderr = stderr_task.await.unwrap_or_default();
            if !status.success() {
                return Err(NodError::artifact(
                    "artifact.nix",
                    format!(
                        "nix dump-path {} failed: {}",
                        entry.path,
                        String::from_utf8_lossy(&stderr).trim()
                    ),
                ));
            }
            let digest = hasher.finalize();
            let expected = decode_nix_sha256(entry.nar_hash.as_deref().unwrap_or(""))?;
            if digest.as_slice() != expected {
                return Err(ArtifactError::HashMismatch {
                    expected: entry.nar_hash.clone().unwrap_or_default(),
                    actual: base64::engine::general_purpose::STANDARD.encode(digest),
                }
                .into());
            }
            if Some(nar_size) != entry.nar_size {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} bytes", entry.nar_size.unwrap_or(0)),
                    actual: format!("{nar_size} bytes"),
                }
                .into());
            }
            output
                .write_all(b"NIXE\0\0\0\0")
                .await
                .map_err(|error| NodError::artifact("artifact.io", error.to_string()))?;
            write_string(&mut output, &entry.path).await?;
            write_u64(&mut output, entry.references.len() as u64).await?;
            for reference in &entry.references {
                write_string(&mut output, reference).await?;
            }
            write_string(&mut output, entry.deriver.as_deref().unwrap_or("")).await?;
            write_u64(&mut output, 0).await?;
            bytes_done = bytes_done.saturating_add(nar_size);
            let _ = index;
        }
        // Stream terminator: Nix export streams end with a zero version word.
        write_u64(&mut output, 0).await?;
        output.flush().await.map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("cannot flush export stream: {error}"),
            )
        })?;
        Ok(metadata)
    }

    async fn import_closure(
        &self,
        payload: &Path,
        manifest: &ArtifactManifest,
        trust: &ArtifactTrustPolicy,
        limits: &ArtifactLimits,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactImportReport, NodError> {
        manifest.validate_with_limits(limits)?;
        let nix = manifest.nix.as_ref().ok_or_else(|| {
            ArtifactError::ClosureIncomplete("manifest has no Nix closure metadata".into())
        })?;
        validate_nix_metadata(nix, limits)?;
        trust.verify_manifest(manifest)?;
        trust.verify_nix_metadata(manifest)?;
        let required = required_import_space(manifest.size_bytes);
        ensure_disk_space(required, self.available_bytes().await?)?;
        emit(
            &progress,
            ArtifactProgress {
                phase: "verify".into(),
                chunk_index: None,
                chunks_total: manifest.chunks.len() as u32,
                bytes_done: 0,
                bytes_total: manifest.size_bytes,
                message: Some("verifying Nix export stream metadata".into()),
            },
        );
        let payload_path = payload.to_path_buf();
        let manifest_clone = manifest.clone();
        tokio::task::spawn_blocking(move || verify_export_stream(&payload_path, &manifest_clone))
            .await
            .map_err(|error| {
                NodError::artifact("artifact.io", format!("verify task failed: {error}"))
            })??;
        let already_present = self.has_store_path(&nix.root).await?;
        if already_present {
            let expected = nix
                .path(&nix.root)
                .and_then(|entry| entry.nar_hash.clone())
                .unwrap_or_default();
            let current = self.query_path_info(&nix.root).await?;
            let actual = current
                .path(&nix.root)
                .and_then(|entry| entry.nar_hash.clone())
                .unwrap_or_default();
            if actual != expected {
                return Err(ArtifactError::HashMismatch { expected, actual }.into());
            }
            self.verify_closure_complete(&nix.root, &nix.closure_paths())
                .await?;
            let gc_root = self
                .register_gc_root(&nix.root, &manifest.content_hash.to_hex())
                .await?;
            emit(
                &progress,
                ArtifactProgress {
                    phase: "gc-root".into(),
                    chunk_index: None,
                    chunks_total: manifest.chunks.len() as u32,
                    bytes_done: manifest.size_bytes,
                    bytes_total: manifest.size_bytes,
                    message: Some(gc_root.clone()),
                },
            );
            return Ok(ArtifactImportReport {
                root: nix.root.clone(),
                imported_paths: nix.closure_paths(),
                gc_root: Some(gc_root),
                already_present: true,
            });
        }
        emit(
            &progress,
            ArtifactProgress {
                phase: "import".into(),
                chunk_index: None,
                chunks_total: manifest.chunks.len() as u32,
                bytes_done: 0,
                bytes_total: manifest.size_bytes,
                message: Some(nix.root.clone()),
            },
        );
        self.run_nix_store(&["--import".into()], Some(payload.to_path_buf()))
            .await?;
        self.verify_closure_complete(&nix.root, &nix.closure_paths())
            .await?;
        let gc_root = self
            .register_gc_root(&nix.root, &manifest.content_hash.to_hex())
            .await?;
        emit(
            &progress,
            ArtifactProgress {
                phase: "gc-root".into(),
                chunk_index: None,
                chunks_total: manifest.chunks.len() as u32,
                bytes_done: manifest.size_bytes,
                bytes_total: manifest.size_bytes,
                message: Some(gc_root.clone()),
            },
        );
        Ok(ArtifactImportReport {
            root: nix.root.clone(),
            imported_paths: nix.closure_paths(),
            gc_root: Some(gc_root),
            already_present,
        })
    }

    async fn verify_closure_export(
        &self,
        payload: &Path,
        manifest: &ArtifactManifest,
        trust: &ArtifactTrustPolicy,
        limits: &ArtifactLimits,
    ) -> Result<(), NodError> {
        manifest.validate_with_limits(limits)?;
        let nix = manifest.nix.as_ref().ok_or_else(|| {
            ArtifactError::ClosureIncomplete("manifest has no Nix closure metadata".into())
        })?;
        validate_nix_metadata(nix, limits)?;
        trust.verify_manifest(manifest)?;
        trust.verify_nix_metadata(manifest)?;
        let payload_path = payload.to_path_buf();
        let manifest_clone = manifest.clone();
        tokio::task::spawn_blocking(move || verify_export_stream(&payload_path, &manifest_clone))
            .await
            .map_err(|error| {
                NodError::artifact("artifact.io", format!("verify task failed: {error}"))
            })??;
        Ok(())
    }

    async fn has_store_path(&self, path: &str) -> Result<bool, NodError> {
        validate_nix_store_path(path)?;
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

    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), NodError> {
        validate_nix_store_path(root)?;
        let actual = self.query_requisites(root).await?;
        let mut expected: Vec<String> = expected_paths.to_vec();
        expected.sort();
        expected.dedup();
        if actual != expected {
            let actual_set: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
            let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
            let missing: Vec<&str> = expected_set.difference(&actual_set).copied().collect();
            let extra: Vec<&str> = actual_set.difference(&expected_set).copied().collect();
            return Err(ArtifactError::ClosureIncomplete(format!(
                "closure mismatch for {root}: missing=[{}] extra=[{}]",
                missing.join(","),
                extra.join(",")
            ))
            .into());
        }
        Ok(())
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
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

impl LocalNixStoreAdapter {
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
            validate_nix_store_path(path)?;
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

// --- Streaming Nix export stream verifier ---------------------------------

struct TrackedReader<R: Read> {
    inner: R,
    hasher: Sha256,
    size: u64,
}

impl<R: Read> TrackedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            size: 0,
        }
    }

    fn read_exact_tracked(&mut self, out: &mut [u8]) -> Result<(), NodError> {
        self.inner.read_exact(out).map_err(|error| {
            NodError::artifact(
                "artifact.invalid",
                format!("truncated or malformed NAR archive: {error}"),
            )
        })?;
        self.hasher.update(&*out);
        self.size += out.len() as u64;
        Ok(())
    }

    fn read_u64_tracked(&mut self) -> Result<u64, NodError> {
        let mut bytes = [0u8; 8];
        self.read_exact_tracked(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_string_tracked(&mut self, max_len: usize) -> Result<Vec<u8>, NodError> {
        let len = self.read_u64_tracked()?;
        if len > max_len as u64 {
            return Err(ArtifactError::LimitExceeded(format!(
                "NAR string length {len} exceeds {max_len}"
            ))
            .into());
        }
        let mut bytes = vec![0u8; len as usize];
        self.read_exact_tracked(&mut bytes)?;
        let padding = (8 - (len as usize % 8)) % 8;
        if padding > 0 {
            let mut pad = [0u8; 8];
            self.read_exact_tracked(&mut pad[..padding])?;
            if pad[..padding].iter().any(|byte| *byte != 0) {
                return Err(ArtifactError::InvalidInput("NAR padding must be zero".into()).into());
            }
        }
        Ok(bytes)
    }

    fn skip_token_tracked(&mut self) -> Result<(), NodError> {
        let len = self.read_u64_tracked()?;
        let mut remaining = len;
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let take = remaining.min(buffer.len() as u64) as usize;
            self.read_exact_tracked(&mut buffer[..take])?;
            remaining -= take as u64;
        }
        let padding = (8 - (len as usize % 8)) % 8;
        if padding > 0 {
            let mut pad = [0u8; 8];
            self.read_exact_tracked(&mut pad[..padding])?;
            if pad[..padding].iter().any(|byte| *byte != 0) {
                return Err(ArtifactError::InvalidInput("NAR padding must be zero".into()).into());
            }
        }
        Ok(())
    }

    fn token_string(&mut self, max_len: usize) -> Result<String, NodError> {
        let bytes = self.read_string_tracked(max_len)?;
        String::from_utf8(bytes)
            .map_err(|_| ArtifactError::InvalidInput("NAR token is not valid UTF-8".into()).into())
    }
}

fn read_plain_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool, NodError> {
    let mut offset = 0;
    while offset < buf.len() {
        match reader.read(&mut buf[offset..]) {
            Ok(0) if offset == 0 => return Ok(false),
            Ok(0) => {
                return Err(NodError::artifact(
                    "artifact.invalid",
                    "truncated Nix export stream",
                ))
            }
            Ok(read) => offset += read,
            Err(error) => {
                return Err(NodError::artifact(
                    "artifact.io",
                    format!("cannot read Nix export stream: {error}"),
                ))
            }
        }
    }
    Ok(true)
}

fn read_plain_string<R: Read>(reader: &mut R, max_len: usize) -> Result<String, NodError> {
    let mut len_bytes = [0u8; 8];
    if !read_plain_exact_or_eof(reader, &mut len_bytes)? {
        return Err(NodError::artifact(
            "artifact.invalid",
            "truncated Nix export stream metadata",
        ));
    }
    let len = u64::from_le_bytes(len_bytes);
    if len > max_len as u64 {
        return Err(ArtifactError::LimitExceeded(format!(
            "export stream string length {len} exceeds {max_len}"
        ))
        .into());
    }
    let mut bytes = vec![0u8; len as usize];
    if !read_plain_exact_or_eof(reader, &mut bytes)? && !bytes.is_empty() {
        return Err(NodError::artifact(
            "artifact.invalid",
            "truncated Nix export stream metadata",
        ));
    }
    let padding = (8 - (len as usize % 8)) % 8;
    if padding > 0 {
        let mut pad = [0u8; 8];
        if !read_plain_exact_or_eof(reader, &mut pad[..padding])? {
            return Err(NodError::artifact(
                "artifact.invalid",
                "truncated Nix export stream metadata",
            ));
        }
    }
    String::from_utf8(bytes)
        .map_err(|_| ArtifactError::InvalidInput("export stream string is not UTF-8".into()).into())
}

fn validate_nar_name(name: &str) -> Result<(), NodError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(ArtifactError::PathTraversal(format!("unsafe NAR entry name `{name}`")).into());
    }
    Ok(())
}

fn parse_nar_node<R: Read>(
    reader: &mut TrackedReader<R>,
    depth: usize,
    entries: &mut usize,
) -> Result<(), NodError> {
    if depth > 128 {
        return Err(ArtifactError::LimitExceeded("NAR nesting depth exceeds 128".into()).into());
    }
    *entries += 1;
    if *entries > 1_000_000 {
        return Err(
            ArtifactError::LimitExceeded("NAR entry count exceeds 1,000,000".into()).into(),
        );
    }
    if reader.token_string(16)? != "(" {
        return Err(ArtifactError::InvalidInput("NAR node must start with `(`".into()).into());
    }
    if reader.token_string(16)? != "type" {
        return Err(ArtifactError::InvalidInput("NAR node missing `type`".into()).into());
    }
    let kind = reader.token_string(32)?;
    match kind.as_str() {
        "regular" => {
            let mut saw_contents = false;
            loop {
                let token = reader.token_string(64)?;
                match token.as_str() {
                    ")" => break,
                    "executable" => {
                        let value = reader.token_string(8)?;
                        if !value.is_empty() {
                            return Err(ArtifactError::InvalidInput(
                                "NAR executable marker must be empty".into(),
                            )
                            .into());
                        }
                    }
                    "contents" => {
                        if saw_contents {
                            return Err(ArtifactError::InvalidInput(
                                "NAR regular file has duplicate contents".into(),
                            )
                            .into());
                        }
                        reader.skip_token_tracked()?;
                        saw_contents = true;
                    }
                    other => {
                        return Err(ArtifactError::InvalidInput(format!(
                            "unexpected NAR regular file field `{other}`"
                        ))
                        .into())
                    }
                }
            }
            if !saw_contents {
                return Err(ArtifactError::InvalidInput(
                    "NAR regular file missing contents".into(),
                )
                .into());
            }
        }
        "symlink" => {
            if reader.token_string(16)? != "target" {
                return Err(
                    ArtifactError::InvalidInput("NAR symlink missing target".into()).into(),
                );
            }
            let target = reader.token_string(4096)?;
            if target.contains('\0') {
                return Err(
                    ArtifactError::InvalidInput("NAR symlink target contains NUL".into()).into(),
                );
            }
            if reader.token_string(16)? != ")" {
                return Err(ArtifactError::InvalidInput(
                    "NAR symlink missing closing paren".into(),
                )
                .into());
            }
        }
        "directory" => loop {
            let token = reader.token_string(16)?;
            if token == ")" {
                break;
            }
            if token != "entry" {
                return Err(ArtifactError::InvalidInput(
                    "NAR directory entry missing `entry`".into(),
                )
                .into());
            }
            if reader.token_string(16)? != "(" {
                return Err(ArtifactError::InvalidInput(
                    "NAR directory entry must open a node".into(),
                )
                .into());
            }
            if reader.token_string(16)? != "name" {
                return Err(
                    ArtifactError::InvalidInput("NAR directory entry missing name".into()).into(),
                );
            }
            let name = reader.token_string(255)?;
            validate_nar_name(&name)?;
            if reader.token_string(16)? != "node" {
                return Err(
                    ArtifactError::InvalidInput("NAR directory entry missing node".into()).into(),
                );
            }
            parse_nar_node(reader, depth + 1, entries)?;
            if reader.token_string(16)? != ")" {
                return Err(ArtifactError::InvalidInput(
                    "NAR directory entry missing closing paren".into(),
                )
                .into());
            }
        },
        other => {
            return Err(
                ArtifactError::InvalidInput(format!("unsupported NAR node type `{other}`")).into(),
            )
        }
    }
    Ok(())
}

fn verify_export_stream(payload: &Path, manifest: &ArtifactManifest) -> Result<(), NodError> {
    let nix = manifest.nix.as_ref().ok_or_else(|| {
        ArtifactError::ClosureIncomplete("manifest has no Nix closure metadata".into())
    })?;
    let file = std::fs::File::open(payload).map_err(|error| {
        NodError::artifact(
            "artifact.io",
            format!("cannot open export payload {}: {error}", payload.display()),
        )
    })?;
    let mut reader = BufReader::new(file);
    let mut seen = BTreeSet::new();
    loop {
        let mut version = [0u8; 8];
        if !read_plain_exact_or_eof(&mut reader, &mut version)? {
            break;
        }
        let version = u64::from_le_bytes(version);
        if version == 0 {
            let mut trailing = [0u8; 1];
            if read_plain_exact_or_eof(&mut reader, &mut trailing)? {
                return Err(NodError::artifact(
                    "artifact.invalid",
                    "trailing bytes after Nix export stream terminator",
                ));
            }
            break;
        }
        if version != 1 {
            return Err(NodError::artifact(
                "artifact.invalid",
                format!("unsupported Nix export entry version {version}"),
            ));
        }
        let (nar_hash, nar_size) = {
            let mut tracked = TrackedReader::new(&mut reader);
            if tracked.token_string(64)? != "nix-archive-1" {
                return Err(NodError::artifact(
                    "artifact.invalid",
                    "NAR archive does not start with nix-archive-1",
                ));
            }
            let mut entries = 0usize;
            parse_nar_node(&mut tracked, 0, &mut entries)?;
            (tracked.hasher.clone().finalize(), tracked.size)
        };

        let mut magic = [0u8; 8];
        if !read_plain_exact_or_eof(&mut reader, &mut magic)? {
            return Err(NodError::artifact(
                "artifact.invalid",
                "truncated Nix export metadata",
            ));
        }
        if &magic != b"NIXE\0\0\0\0" {
            return Err(NodError::artifact(
                "artifact.invalid",
                "Nix export metadata marker missing",
            ));
        }
        let path = read_plain_string(&mut reader, 4096)?;
        validate_nix_store_path(&path)?;
        let mut ref_count_bytes = [0u8; 8];
        if !read_plain_exact_or_eof(&mut reader, &mut ref_count_bytes)? {
            return Err(NodError::artifact(
                "artifact.invalid",
                "truncated Nix export references",
            ));
        }
        let ref_count = u64::from_le_bytes(ref_count_bytes);
        if ref_count > 100_000 {
            return Err(ArtifactError::LimitExceeded(
                "Nix export reference count exceeds 100,000".into(),
            )
            .into());
        }
        let mut references = Vec::new();
        for _ in 0..ref_count {
            let reference = read_plain_string(&mut reader, 4096)?;
            validate_nix_store_path(&reference)?;
            references.push(reference);
        }
        references.sort();
        references.dedup();
        let deriver_raw = read_plain_string(&mut reader, 4096)?;
        let deriver = if deriver_raw.is_empty() {
            None
        } else {
            validate_nix_store_path(&deriver_raw)?;
            Some(deriver_raw)
        };
        let extension = read_plain_string(&mut reader, 64)?;
        if !extension.is_empty() {
            return Err(NodError::artifact(
                "artifact.invalid",
                "unsupported non-empty Nix export extension field",
            ));
        }
        let entry = nix.path(&path).ok_or_else(|| {
            ArtifactError::ClosureIncomplete(format!(
                "export stream contains path `{path}` not present in manifest"
            ))
        })?;
        if !seen.insert(path.clone()) {
            return Err(NodError::artifact(
                "artifact.invalid",
                format!("duplicate path `{path}` in Nix export stream"),
            ));
        }
        let expected_hash = decode_nix_sha256(entry.nar_hash.as_deref().unwrap_or(""))?;
        if nar_hash.as_slice() != expected_hash {
            return Err(ArtifactError::HashMismatch {
                expected: entry.nar_hash.clone().unwrap_or_default(),
                actual: format!(
                    "sha256-{}",
                    base64::engine::general_purpose::STANDARD.encode(nar_hash)
                ),
            }
            .into());
        }
        if Some(nar_size) != entry.nar_size {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", entry.nar_size.unwrap_or(0)),
                actual: format!("{nar_size} bytes"),
            }
            .into());
        }
        let mut expected_refs = entry.references.clone();
        expected_refs.sort();
        expected_refs.dedup();
        if references != expected_refs {
            return Err(ArtifactError::ClosureIncomplete(format!(
                "references for `{path}` do not match manifest metadata"
            ))
            .into());
        }
        if deriver != entry.deriver {
            return Err(ArtifactError::ClosureIncomplete(format!(
                "deriver for `{path}` does not match manifest metadata"
            ))
            .into());
        }
    }
    let expected: BTreeSet<String> = nix.paths.iter().map(|entry| entry.path.clone()).collect();
    if seen != expected {
        let missing: Vec<&String> = expected.difference(&seen).collect();
        let extra: Vec<&String> = seen.difference(&expected).collect();
        return Err(ArtifactError::ClosureIncomplete(format!(
            "export stream closure mismatch: missing=[{}] extra=[{}]",
            missing
                .iter()
                .map(|value| value.as_str())
                .collect::<Vec<_>>()
                .join(","),
            extra
                .iter()
                .map(|value| value.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
    const ROOT: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
    const DERIVER: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root.drv";
    const NAR_HASH: &str = "sha256-HDfQGvQL4ugGkd48w99EN3ppmvuxfGjwgJZLL9Bx/BM=";

    fn entry(
        references: Vec<&str>,
        deriver: Option<&str>,
        ca: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "references": references,
            "deriver": deriver,
            "narHash": NAR_HASH,
            "narSize": 120,
            "signatures": ["nod-test-1:c2lnbmF0dXJl"],
            "ca": ca
        })
    }

    #[test]
    fn parse_path_info_accepts_array_and_map_shapes() {
        let root_entry = entry(vec![BASE], Some(DERIVER), serde_json::Value::Null);
        let base_entry = entry(Vec::new(), None, serde_json::Value::Null);

        let mut root_with_path = root_entry.clone();
        root_with_path["path"] = serde_json::Value::String(ROOT.to_string());
        let mut base_with_path = base_entry.clone();
        base_with_path["path"] = serde_json::Value::String(BASE.to_string());
        let array = serde_json::Value::Array(vec![base_with_path, root_with_path]).to_string();

        let mut map = serde_json::Map::new();
        map.insert(ROOT.to_string(), root_entry);
        map.insert(BASE.to_string(), base_entry);
        let map = serde_json::Value::Object(map).to_string();

        let from_array = parse_path_info(&array, ROOT).unwrap();
        let from_map = parse_path_info(&map, ROOT).unwrap();
        assert_eq!(from_array, from_map);
        assert_eq!(from_array.root, ROOT);
        assert_eq!(from_array.paths.len(), 2);
        let root = from_array.path(ROOT).unwrap();
        assert_eq!(root.references, vec![BASE.to_string()]);
        assert_eq!(root.deriver.as_deref(), Some(DERIVER));
        assert_eq!(root.nar_hash.as_deref(), Some(NAR_HASH));
        assert_eq!(root.nar_size, Some(120));
        assert_eq!(root.signatures, vec!["nod-test-1:c2lnbmF0dXJl".to_string()]);
        assert!(!root.content_addressed);
    }

    #[test]
    fn parse_path_info_accepts_nix_format_two_basenames() {
        let root_basename = ROOT.strip_prefix("/nix/store/").unwrap();
        let base_basename = BASE.strip_prefix("/nix/store/").unwrap();
        let deriver_basename = DERIVER.strip_prefix("/nix/store/").unwrap();
        let mut info = serde_json::Map::new();
        info.insert(
            root_basename.to_string(),
            entry(
                vec![base_basename],
                Some(deriver_basename),
                serde_json::Value::Null,
            ),
        );
        info.insert(
            base_basename.to_string(),
            entry(
                Vec::new(),
                None,
                serde_json::json!({"method": "nar", "hash": NAR_HASH}),
            ),
        );
        let raw = serde_json::json!({
            "version": 2,
            "storeDir": "/nix/store",
            "info": serde_json::Value::Object(info)
        })
        .to_string();
        let parsed = parse_path_info(&raw, ROOT).unwrap();
        let root = parsed.path(ROOT).unwrap();
        assert_eq!(root.references, vec![BASE.to_string()]);
        assert_eq!(root.deriver.as_deref(), Some(DERIVER));
        assert!(!root.content_addressed);
        assert!(parsed.path(BASE).unwrap().content_addressed);
    }

    #[test]
    fn path_info_contains_handles_missing_and_present_shapes() {
        let array_present = serde_json::json!([{"path": ROOT, "valid": true}]);
        let array_missing = serde_json::json!([{"path": ROOT, "valid": false}]);
        let map_present = serde_json::json!({ROOT: {"narSize": 120}});
        let map_missing = serde_json::json!({ROOT: null});
        let basename = ROOT.strip_prefix("/nix/store/").unwrap();
        let v2_present = serde_json::json!({
            "version": 2,
            "storeDir": "/nix/store",
            "info": {basename: {"narSize": 120}}
        });
        let v2_missing = serde_json::json!({
            "version": 2,
            "storeDir": "/nix/store",
            "info": {basename: null}
        });
        assert!(path_info_contains(&array_present, ROOT));
        assert!(!path_info_contains(&array_missing, ROOT));
        assert!(path_info_contains(&map_present, ROOT));
        assert!(!path_info_contains(&map_missing, ROOT));
        assert!(path_info_contains(&v2_present, ROOT));
        assert!(!path_info_contains(&v2_missing, ROOT));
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
        assert!(adapter
            .acquire_gc_root_lease("lease", &["/tmp/not-a-store-path".to_string()])
            .await
            .is_err());
        let lease = GcRootLease {
            lease_id: "lease".into(),
            entries: vec![GcRootLeaseEntry {
                store_path: valid_path,
                root_link: "/etc/passwd".into(),
            }],
        };
        assert!(adapter.release_gc_root_lease(&lease).await.is_err());
        assert!(adapter.has_gc_root_lease(&lease).await.is_err());
        let bad_store = GcRootLease {
            lease_id: "lease".into(),
            entries: vec![GcRootLeaseEntry {
                store_path: "/tmp/not-store".into(),
                root_link: dir
                    .path()
                    .join("gcroots")
                    .join("lease.root")
                    .display()
                    .to_string(),
            }],
        };
        assert!(bad_store.validate().is_err());
    }
}
