//! Nix CLI raw-NAR export adapter for native `cache push`.
//!
//! Uses `nix path-info --json --sigs` for metadata and `nix store dump-path`
//! for raw NAR bytes, verifying the dumped NAR against the recorded SHA-256
//! hash and size before returning it.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use nod_domain::artifact::{validate_nix_store_path, ArtifactError, ArtifactLimits};
use nod_domain::cache::model::{CacheLimits, StorePathMetadata};
use nod_domain::cache::nix::NixSha256;
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheNixExportPort;

/// Nix CLI NAR export adapter.
#[derive(Debug, Clone)]
pub struct LocalCacheNixExport {
    store_root: Option<PathBuf>,
    nix_bin: String,
}

impl LocalCacheNixExport {
    /// Creates an adapter for the system store or a custom `--store` root.
    pub fn new(store_root: Option<PathBuf>) -> Self {
        Self {
            store_root,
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
}

fn normalize_store_path(raw: &str, store_dir: &str) -> String {
    if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("{}/{}", store_dir.trim_end_matches('/'), raw)
    }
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
