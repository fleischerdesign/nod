//! Nix CLI raw-NAR export/import adapter for the cache engine.
//!
//! Uses `nix path-info --json --sigs` for metadata and `nix store dump-path`
//! for raw NAR bytes, verifying the dumped NAR against the recorded SHA-256
//! hash and size before returning it. Tier 0 exports hold temporary GC-root
//! leases; imports write a verified Nix export stream and register a GC root.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

use nod_domain::artifact::{
    ensure_disk_space, required_import_space, validate_nix_store_path, ArtifactError, ArtifactHash,
    ArtifactLimits,
};
use nod_domain::cache::model::{CacheLimits, CacheManifest, CacheTrustPolicy, StorePathMetadata};
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::peer::{CacheGcRootLease, CacheImportOutcome};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheNixExportPort;
use nod_domain::time::now;

/// Nix CLI NAR export adapter.
#[derive(Debug, Clone)]
pub struct LocalCacheNixExport {
    store_root: Option<PathBuf>,
    gc_roots_dir: PathBuf,
    lease_roots_dir: PathBuf,
    nix_bin: String,
}

impl LocalCacheNixExport {
    /// Creates an adapter for the system store or a custom `--store` root.
    pub fn new(
        store_root: Option<PathBuf>,
        gc_roots_dir: impl Into<PathBuf>,
        lease_roots_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            store_root,
            gc_roots_dir: gc_roots_dir.into(),
            lease_roots_dir: lease_roots_dir.into(),
            nix_bin: "nix".to_string(),
        }
    }

    /// Overrides the Nix binary name/path (used by tests).
    pub fn with_nix_bin(mut self, nix_bin: impl Into<String>) -> Self {
        self.nix_bin = nix_bin.into();
        self
    }

    async fn query(&self, args: &[String]) -> Result<String, NodError> {
        let output = Command::new(&self.nix_bin)
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                NodError::artifact("cache.nix", format!("cannot launch nix: {error}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(NodError::artifact(
                "cache.nix",
                format!("nix {} failed: {}", args.join(" "), stderr.trim()),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn nix_store_global_args(&self) -> Vec<String> {
        match &self.store_root {
            Some(root) => vec!["--store".into(), root.display().to_string()],
            None => Vec::new(),
        }
    }

    async fn run_nix_store(
        &self,
        operation_args: &[String],
        stdin_file: Option<PathBuf>,
    ) -> Result<String, NodError> {
        let mut command = Command::new("nix-store");
        command.args(self.nix_store_global_args());
        command.args(operation_args);
        command.kill_on_drop(true);
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        if let Some(path) = stdin_file {
            let file = tokio::fs::File::open(&path).await.map_err(|error| {
                NodError::artifact(
                    "cache.nix",
                    format!("cannot open Nix import stream {}: {error}", path.display()),
                )
            })?;
            command.stdin(Stdio::from(file.into_std().await));
        } else {
            command.stdin(Stdio::null());
        }
        let output = command.output().await.map_err(|error| {
            NodError::artifact("cache.nix", format!("cannot launch nix-store: {error}"))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(NodError::artifact(
                "cache.nix",
                format!(
                    "nix-store {} failed: {}",
                    operation_args.join(" "),
                    stderr.trim()
                ),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    async fn register_persistent_gc_root(&self, root: &str) -> Result<String, NodError> {
        self.register_gc_root_in(
            &self.gc_roots_dir,
            root,
            &format!("path-{}", ArtifactHash::of_bytes(root.as_bytes()).to_hex()),
        )
        .await
    }

    async fn register_gc_root_in(
        &self,
        dir: &Path,
        root: &str,
        label: &str,
    ) -> Result<String, NodError> {
        tokio::fs::create_dir_all(dir).await.map_err(|error| {
            NodError::artifact(
                "cache.gc_root",
                format!("cannot create GC root directory {}: {error}", dir.display()),
            )
        })?;
        let link = dir.join(format!("{label}.root"));
        match tokio::fs::remove_file(&link).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(NodError::artifact(
                    "cache.gc_root",
                    format!("cannot replace GC root {}: {error}", link.display()),
                ))
            }
        }
        self.run_nix_store(
            &[
                "--add-root".into(),
                link.display().to_string(),
                "-r".into(),
                root.to_string(),
            ],
            None,
        )
        .await?;
        Ok(link.display().to_string())
    }

    async fn run_import_stream(&self, export_path: &Path) -> Result<(), NodError> {
        self.run_nix_store(&["--import".into()], Some(export_path.to_path_buf()))
            .await
            .map(|_| ())
    }

    async fn query_requisites(&self, root: &str) -> Result<Vec<String>, NodError> {
        let stdout = self
            .run_nix_store(
                &["--query".into(), "--requisites".into(), root.to_string()],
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
}

fn sha256_file(path: &Path) -> Result<(NixSha256, u64), NodError> {
    let mut file = File::open(path).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!("cannot open {}: {error}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Ok((NixSha256::from_bytes(bytes), total))
}

fn write_export_u64(file: &mut File, value: u64) -> Result<(), NodError> {
    file.write_all(&value.to_le_bytes()).map_err(|error| {
        NodError::artifact("cache.io", format!("cannot write export stream: {error}"))
    })
}

fn write_export_string(file: &mut File, value: &str) -> Result<(), NodError> {
    let bytes = value.as_bytes();
    write_export_u64(file, bytes.len() as u64)?;
    file.write_all(bytes).map_err(|error| {
        NodError::artifact("cache.io", format!("cannot write export stream: {error}"))
    })?;
    let padding = (8 - (bytes.len() % 8)) % 8;
    if padding > 0 {
        file.write_all(&vec![0u8; padding]).map_err(|error| {
            NodError::artifact("cache.io", format!("cannot write export stream: {error}"))
        })?;
    }
    Ok(())
}

fn write_manifest_export_stream(
    nar_path: &Path,
    export_path: &Path,
    manifest: &CacheManifest,
) -> Result<(), NodError> {
    let mut input = File::open(nar_path).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!("cannot open raw NAR {}: {error}", nar_path.display()),
        )
    })?;
    let mut output = File::create(export_path).map_err(|error| {
        NodError::artifact(
            "cache.io",
            format!(
                "cannot create Nix export stream {}: {error}",
                export_path.display()
            ),
        )
    })?;
    write_export_u64(&mut output, 1)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer).map_err(|error| {
            NodError::artifact("cache.io", format!("cannot read raw NAR: {error}"))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as u64);
        output.write_all(&buffer[..read]).map_err(|error| {
            NodError::artifact(
                "cache.io",
                format!("cannot write Nix export stream: {error}"),
            )
        })?;
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    let actual = NixSha256::from_bytes(bytes);
    if actual != manifest.nar_hash || total != manifest.nar_size {
        let _ = std::fs::remove_file(export_path);
        return Err(ArtifactError::HashMismatch {
            expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
            actual: format!("{actual} / {total} bytes"),
        }
        .into());
    }
    output.write_all(b"NIXE\0\0\0\0").map_err(|error| {
        NodError::artifact("cache.io", format!("cannot write export metadata: {error}"))
    })?;
    write_export_string(&mut output, &manifest.store_path)?;
    write_export_u64(&mut output, manifest.references.len() as u64)?;
    for reference in &manifest.references {
        write_export_string(&mut output, reference)?;
    }
    write_export_string(&mut output, manifest.deriver.as_deref().unwrap_or(""))?;
    // Extension field is empty for standard Nix export streams.
    write_export_string(&mut output, "")?;
    write_export_u64(&mut output, 0)?;
    output.flush().map_err(|error| {
        NodError::artifact("cache.io", format!("cannot flush export stream: {error}"))
    })?;
    output.sync_all().ok();
    Ok(())
}

fn validate_export_manifest(
    manifest: &CacheManifest,
    trust: &CacheTrustPolicy,
    limits: &CacheLimits,
) -> Result<(), NodError> {
    manifest.validate(limits)?;
    trust.verify_manifest(manifest)?;
    trust.verify_nix_signatures(manifest)?;
    Ok(())
}

fn normalize_store_path(raw: &str, store_dir: &str) -> String {
    if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("{}/{}", store_dir.trim_end_matches('/'), raw)
    }
}

fn path_info_contains(value: &serde_json::Value, path: &str, store_dir: &str) -> bool {
    if let Some(entries) = value.as_array() {
        return entries.iter().any(|entry| {
            entry
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(|raw| normalize_store_path(raw, store_dir))
                == Some(path.to_string())
                && entry.get("valid").and_then(serde_json::Value::as_bool) != Some(false)
        });
    }
    if let Some(object) = value.as_object() {
        if let Some(info) = object.get("info").and_then(serde_json::Value::as_object) {
            let basename = path.strip_prefix(&format!("{store_dir}/")).unwrap_or(path);
            return info.get(basename).is_some_and(|entry| !entry.is_null());
        }
        return object.get(path).is_some_and(|entry| !entry.is_null());
    }
    false
}

fn parse_path_info_metadata(raw: &str, root: &str) -> Result<Vec<StorePathMetadata>, NodError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        NodError::artifact(
            "cache.nix",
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
        for entry in array {
            if entry.get("valid").and_then(serde_json::Value::as_bool) == Some(false) {
                continue;
            }
            let path = entry
                .get("path")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| NodError::artifact("cache.nix", "path-info entry missing path"))?;
            entries.push((path, entry));
        }
    } else if let Some(object) = value.as_object() {
        if let Some(info) = object.get("info").and_then(serde_json::Value::as_object) {
            for (key, entry) in info {
                entries.push((key.as_str(), entry));
            }
        } else {
            for (key, entry) in object {
                if key.starts_with('/') {
                    entries.push((key.as_str(), entry));
                }
            }
        }
    } else {
        return Err(NodError::artifact(
            "cache.nix",
            "nix path-info output is not a JSON array or object",
        ));
    }
    let mut out = Vec::with_capacity(entries.len());
    for (raw_path, entry) in entries {
        let store_path = normalize_store_path(raw_path, &store_dir);
        validate_nix_store_path(&store_path)?;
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
        let nar_hash_raw = entry
            .get("narHash")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                NodError::artifact(
                    "cache.nix",
                    format!("path-info entry for {store_path} is missing narHash"),
                )
            })?;
        let nar_hash = NixSha256::parse_sri(nar_hash_raw)?;
        let nar_size = entry
            .get("narSize")
            .and_then(serde_json::Value::as_u64)
            .filter(|size| *size > 0)
            .ok_or_else(|| {
                NodError::artifact(
                    "cache.nix",
                    format!("path-info entry for {store_path} is missing narSize"),
                )
            })?;
        let mut signatures: Vec<String> = entry
            .get("signatures")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        signatures.sort();
        signatures.dedup();
        let ca = entry
            .get("ca")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let metadata = StorePathMetadata {
            store_path,
            nar_hash,
            nar_size,
            references,
            deriver,
            ca,
            signatures,
        };
        metadata.validate()?;
        out.push(metadata);
    }
    out.sort_by(|left, right| left.store_path.cmp(&right.store_path));
    if !out.iter().any(|entry| entry.store_path == root) {
        return Err(ArtifactError::ClosureIncomplete(format!(
            "root `{root}` is missing from nix path-info output"
        ))
        .into());
    }
    Ok(out)
}

#[async_trait]
impl CacheNixExportPort for LocalCacheNixExport {
    async fn query_paths(
        &self,
        root: &str,
        closure: bool,
    ) -> Result<Vec<StorePathMetadata>, NodError> {
        validate_nix_store_path(root)?;
        let mut args = vec!["path-info".to_string(), "--json".into(), "--sigs".into()];
        if closure {
            args.push("--recursive".into());
        }
        if let Some(store_root) = &self.store_root {
            args.push("--store".into());
            args.push(store_root.display().to_string());
        }
        args.push(root.to_string());
        let stdout = self.query(&args).await?;
        parse_path_info_metadata(&stdout, root)
    }

    async fn export_nar(
        &self,
        metadata: &StorePathMetadata,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError> {
        metadata.validate()?;
        if metadata.nar_size > limits.max_nar_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "NAR size {} exceeds {}",
                metadata.nar_size, limits.max_nar_bytes
            ))
            .into());
        }
        let mut args = vec!["store".to_string(), "dump-path".into()];
        if let Some(store_root) = &self.store_root {
            args.push("--store".into());
            args.push(store_root.display().to_string());
        }
        args.push(metadata.store_path.clone());
        let mut command = Command::new(&self.nix_bin);
        command
            .args(&args)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            NodError::artifact("cache.nix", format!("cannot launch nix dump-path: {error}"))
        })?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| NodError::artifact("cache.nix", "nix dump-path exposed no stdout"))?;
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut buffer).await;
            }
            buffer
        });
        let mut file = tokio::fs::File::create(destination)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "cache.io",
                    format!("cannot create NAR temp {}: {error}", destination.display()),
                )
            })?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = tokio::io::AsyncReadExt::read(&mut stdout, &mut buffer)
                .await
                .map_err(|error| {
                    NodError::artifact("cache.io", format!("cannot read NAR export: {error}"))
                })?;
            if read == 0 {
                break;
            }
            size = size.saturating_add(read as u64);
            if size > limits.max_nar_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "exported NAR exceeds {} bytes",
                    limits.max_nar_bytes
                ))
                .into());
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read]).await.map_err(|error| {
                NodError::artifact("cache.io", format!("cannot write NAR export: {error}"))
            })?;
        }
        file.flush().await.map_err(|error| {
            NodError::artifact("cache.io", format!("cannot flush NAR export: {error}"))
        })?;
        drop(file);
        let status = child.wait().await.map_err(|error| {
            NodError::artifact(
                "cache.nix",
                format!("cannot wait for nix dump-path: {error}"),
            )
        })?;
        let stderr = stderr_task.await.unwrap_or_default();
        if !status.success() {
            let _ = tokio::fs::remove_file(destination).await;
            return Err(NodError::artifact(
                "cache.nix",
                format!(
                    "nix dump-path failed for {}: {}",
                    metadata.store_path,
                    String::from_utf8_lossy(&stderr).trim()
                ),
            ));
        }
        let digest = hasher.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        let actual = NixSha256::from_bytes(bytes);
        if actual != metadata.nar_hash {
            let _ = tokio::fs::remove_file(destination).await;
            return Err(ArtifactError::HashMismatch {
                expected: metadata.nar_hash.to_narinfo(),
                actual: actual.to_narinfo(),
            }
            .into());
        }
        if size != metadata.nar_size {
            let _ = tokio::fs::remove_file(destination).await;
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", metadata.nar_size),
                actual: format!("{size} bytes"),
            }
            .into());
        }
        let _ = ArtifactLimits::default();
        Ok(())
    }

    async fn acquire_gc_root(&self, store_path: &str) -> Result<CacheGcRootLease, NodError> {
        validate_nix_store_path(store_path)?;
        let lease_id = Uuid::new_v4();
        let label = format!(
            "lease-{}-{}",
            ArtifactHash::of_bytes(store_path.as_bytes()),
            lease_id
        );
        let link = self
            .register_gc_root_in(&self.lease_roots_dir, store_path, &label)
            .await?;
        Ok(CacheGcRootLease {
            lease_id,
            store_path: store_path.to_string(),
            link_path: PathBuf::from(link),
            acquired_at: now(),
        })
    }

    async fn release_gc_root(&self, lease: &CacheGcRootLease) -> Result<(), NodError> {
        if !lease.link_path.starts_with(&self.lease_roots_dir) {
            return Err(ArtifactError::PathTraversal(format!(
                "refusing to remove non-lease GC root {}",
                lease.link_path.display()
            ))
            .into());
        }
        match tokio::fs::remove_file(&lease.link_path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(NodError::artifact(
                "cache.gc_root",
                format!(
                    "cannot release GC root {}: {error}",
                    lease.link_path.display()
                ),
            )),
        }
    }

    async fn cleanup_stale_gc_roots(&self) -> Result<u64, NodError> {
        let dir = &self.lease_roots_dir;
        if !dir.exists() {
            return Ok(0);
        }
        let mut entries = tokio::fs::read_dir(dir).await.map_err(|error| {
            NodError::artifact(
                "cache.gc_root",
                format!(
                    "cannot scan GC root lease directory {}: {error}",
                    dir.display()
                ),
            )
        })?;
        let mut removed = 0u64;
        while let Some(entry) = entries.next_entry().await.map_err(|error| {
            NodError::artifact(
                "cache.gc_root",
                format!("cannot scan GC root leases: {error}"),
            )
        })? {
            let path = entry.path();
            match tokio::fs::remove_file(&path).await {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(NodError::artifact(
                        "cache.gc_root",
                        format!("cannot clean stale GC root {}: {error}", path.display()),
                    ))
                }
            }
        }
        Ok(removed)
    }

    async fn has_store_path(&self, store_path: &str) -> Result<bool, NodError> {
        validate_nix_store_path(store_path)?;
        let mut args = vec!["path-info".to_string(), "--json".into()];
        if let Some(store_root) = &self.store_root {
            args.push("--store".into());
            args.push(store_root.display().to_string());
        }
        args.push(store_path.to_string());
        let output = Command::new(&self.nix_bin)
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                NodError::artifact("cache.nix", format!("cannot launch nix: {error}"))
            })?;
        if !output.status.success() {
            return Ok(false);
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
            NodError::artifact(
                "cache.nix",
                format!("cannot parse nix path-info output: {error}"),
            )
        })?;
        let store_dir = value
            .get("storeDir")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("/nix/store")
            .trim_end_matches('/');
        Ok(path_info_contains(&value, store_path, store_dir))
    }

    async fn import_nar_manifest(
        &self,
        nar_path: &Path,
        manifest: &CacheManifest,
        trust: &CacheTrustPolicy,
        limits: &CacheLimits,
    ) -> Result<CacheImportOutcome, NodError> {
        validate_export_manifest(manifest, trust, limits)?;
        crate::cache::nar::validate_nar_file(nar_path)?;
        ensure_disk_space(
            required_import_space(manifest.nar_size),
            self.available_bytes().await?,
        )?;
        if self.has_store_path(&manifest.store_path).await? {
            let existing = self.query_paths(&manifest.store_path, false).await?;
            let has_metadata = existing
                .iter()
                .find(|entry| entry.store_path == manifest.store_path)
                .cloned()
                .ok_or_else(|| {
                    NodError::artifact(
                        "cache.nix",
                        "local store path metadata disappeared during import check",
                    )
                })?;
            if has_metadata.nar_hash != manifest.nar_hash
                || has_metadata.nar_size != manifest.nar_size
            {
                return Err(NodError::artifact(
                    "cache.conflict",
                    "local store path conflicts with manifest NAR hash/size",
                ));
            }
            let gc_root = self
                .register_persistent_gc_root(&manifest.store_path)
                .await?;
            return Ok(CacheImportOutcome {
                root: manifest.store_path.clone(),
                imported_paths: vec![manifest.store_path.clone()],
                gc_root,
                already_present: true,
            });
        }
        let (hash, size) = sha256_file(nar_path)?;
        if hash != manifest.nar_hash || size != manifest.nar_size {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
                actual: format!("{hash} / {size} bytes"),
            }
            .into());
        }
        let parent = nar_path.parent().ok_or_else(|| {
            NodError::artifact("cache.io", "NAR import source has no parent directory")
        })?;
        let export_path = parent.join(format!("export-{}.tmp", Uuid::new_v4()));
        let result = async {
            write_manifest_export_stream(nar_path, &export_path, manifest)?;
            self.run_import_stream(&export_path).await?;
            if !self.has_store_path(&manifest.store_path).await? {
                return Err(NodError::artifact(
                    "cache.import",
                    format!("Nix import did not materialize {}", manifest.store_path),
                ));
            }
            let gc_root = self
                .register_persistent_gc_root(&manifest.store_path)
                .await?;
            Ok(CacheImportOutcome {
                root: manifest.store_path.clone(),
                imported_paths: vec![manifest.store_path.clone()],
                gc_root,
                already_present: false,
            })
        }
        .await;
        let _ = tokio::fs::remove_file(&export_path).await;
        result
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
            return Err(ArtifactError::ClosureIncomplete(format!(
                "local Nix closure for {root} does not match expected closure"
            ))
            .into());
        }
        Ok(())
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        let path = self
            .store_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/nix/store"));
        let probe = if path.exists() {
            path
        } else {
            path.parent().unwrap_or(Path::new("/")).to_path_buf()
        };
        let c_path = std::ffi::CString::new(probe.as_os_str().as_encoded_bytes())
            .map_err(|_| NodError::artifact("cache.io", "store path contains NUL bytes"))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if result != 0 {
            return Err(NodError::artifact(
                "cache.io",
                format!(
                    "cannot stat filesystem for {}: {}",
                    probe.display(),
                    std::io::Error::last_os_error()
                ),
            ));
        }
        Ok((stat.f_frsize as u64).saturating_mul(stat.f_bavail as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
    const BASE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";

    #[test]
    fn parses_nix_path_info_shapes_into_store_metadata() {
        let raw = serde_json::json!([
            {
                "path": BASE,
                "narHash": "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
                "narSize": 10,
                "references": [],
                "deriver": "unknown-deriver",
                "signatures": []
            },
            {
                "path": ROOT,
                "narHash": "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
                "narSize": 20,
                "references": [BASE],
                "deriver": "unknown-deriver",
                "signatures": [],
                "ca": "fixed:sha256:abc"
            }
        ])
        .to_string();
        let parsed = parse_path_info_metadata(&raw, ROOT).unwrap();
        assert_eq!(parsed.len(), 2);
        let root = parsed
            .iter()
            .find(|entry| entry.store_path == ROOT)
            .unwrap();
        assert_eq!(root.nar_size, 20);
        assert_eq!(root.references, vec![BASE.to_string()]);
        assert_eq!(root.deriver, None);
        assert_eq!(root.ca.as_deref(), Some("fixed:sha256:abc"));
        assert!(
            parse_path_info_metadata(&raw, "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-x")
                .is_err()
        );
    }
}
