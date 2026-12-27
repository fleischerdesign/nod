//! Shared Nix CLI adapter for core store-path distribution.
//!
//! Consolidates Nix metadata queries (Lix and Nix 2.33+ JSON shapes, spooled
//! and externally sorted with bounded memory), raw NAR export/import with
//! SHA-256/size verification, local validity checks using store DB metadata
//! (never re-hashing already-present paths), requisites verification, GC-root
//! leases/persistent roots, disk preflight and single-path import preserving
//! Nix signatures/CA metadata.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::Deserializer;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

use nod_domain::ports::store_path::{
    StoreClosureStream, StorePathGcLeasePort, StorePathListStream, StorePathNixPort,
};
use nod_domain::store_path::path::NixSha256;
use nod_domain::store_path::{
    validate_ca_field, validate_nix_store_path, ChunkingSpec, ExportedNar, NarChunk,
    StoreClosureEntry, StorePathError, StorePathGcLease, StorePathImportOutcome, StorePathLimits,
    StorePathManifest, StorePathMetadata, StorePathValidity,
};
use nod_domain::time::to_unix_secs;

use crate::state::shared::ensure_shared_dir;
use crate::store_path::gc_roots::LocalStorePathGcRoots;
use crate::store_path::nar::{validate_nar_file_with_limits, NarValidationLimits};
use crate::store_path::spool::{ExternalSorter, SortedSpool, SortedSpoolReader};

/// Serve protocol constants for local `nix-store --serve --write`.
const SERVE_MAGIC_1: u64 = 0x390c_9deb;
const SERVE_MAGIC_2: u64 = 0x5452_eecb;
const SERVE_PROTOCOL_VERSION: u64 = (2 << 8) | 7;
const SERVE_OP_ADD_TO_STORE_NAR: u64 = 9;

/// Local Nix store adapter shared by core store-path distribution and the
/// cache/artifact wrappers.
pub struct LocalStorePathNix {
    store_root: Option<PathBuf>,
    temp_dir: PathBuf,
    nix_bin: String,
    nix_store_bin: String,
    free_space_override: Option<u64>,
    gc_roots: LocalStorePathGcRoots,
}

impl std::fmt::Debug for LocalStorePathNix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalStorePathNix")
            .field("store_root", &self.store_root)
            .field("temp_dir", &self.temp_dir)
            .field("nix_bin", &self.nix_bin)
            .finish_non_exhaustive()
    }
}

impl Clone for LocalStorePathNix {
    fn clone(&self) -> Self {
        Self {
            store_root: self.store_root.clone(),
            temp_dir: self.temp_dir.clone(),
            nix_bin: self.nix_bin.clone(),
            nix_store_bin: self.nix_store_bin.clone(),
            free_space_override: self.free_space_override,
            gc_roots: self.gc_roots.clone(),
        }
    }
}

impl LocalStorePathNix {
    /// Creates an adapter for the system store or a custom `--store` root.
    pub fn new(
        store_root: Option<PathBuf>,
        leases_dir: impl Into<PathBuf>,
        roots_dir: impl Into<PathBuf>,
        temp_dir: impl Into<PathBuf>,
    ) -> Self {
        let leases_dir = leases_dir.into();
        let roots_dir = roots_dir.into();
        let gc_roots =
            LocalStorePathGcRoots::new(store_root.clone(), leases_dir.clone(), roots_dir);
        Self {
            store_root,
            temp_dir: temp_dir.into(),
            nix_bin: "nix".to_string(),
            nix_store_bin: "nix-store".to_string(),
            free_space_override: None,
            gc_roots,
        }
    }

    /// Overrides the `nix` binary name/path (tests).
    pub fn with_nix_bin(mut self, bin: impl Into<String>) -> Self {
        self.nix_bin = bin.into();
        self
    }

    /// Overrides the `nix-store` binary name/path (tests).
    pub fn with_nix_store_bin(mut self, bin: impl Into<String>) -> Self {
        self.nix_store_bin = bin.into();
        self.gc_roots = self.gc_roots.with_nix_store_bin(self.nix_store_bin.clone());
        self
    }

    /// Overrides reported free disk space (test hook).
    pub fn with_free_space_override(mut self, bytes: u64) -> Self {
        self.free_space_override = Some(bytes);
        self.gc_roots = self.gc_roots.with_free_space_override(bytes);
        self
    }

    /// Configures stale temporary lease cleanup TTL.
    pub fn with_stale_lease_ttl_secs(mut self, ttl_secs: u64) -> Self {
        self.gc_roots = self.gc_roots.with_stale_lease_ttl_secs(ttl_secs);
        self
    }

    /// Shared GC-root adapter.
    pub fn gc_roots(&self) -> &LocalStorePathGcRoots {
        &self.gc_roots
    }

    /// Configured store root, if any.
    pub fn store_root(&self) -> Option<&Path> {
        self.store_root.as_deref()
    }

    /// Temporary directory used for spools/exports.
    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }

    fn store_global_args(&self) -> Vec<String> {
        match &self.store_root {
            Some(root) => vec!["--store".into(), root.display().to_string()],
            None => Vec::new(),
        }
    }

    fn ensure_temp_dir(&self) -> Result<(), StorePathError> {
        ensure_shared_dir(&self.temp_dir).map_err(|error| {
            StorePathError::Io(format!(
                "cannot create temp directory {}: {error}",
                self.temp_dir.display()
            ))
        })
    }

    fn temp_path(&self, prefix: &str) -> Result<PathBuf, StorePathError> {
        self.ensure_temp_dir()?;
        Ok(self
            .temp_dir
            .join(format!("{prefix}-{}.tmp", Uuid::new_v4())))
    }

    fn classify_nix_error(stderr: &str, fallback: StorePathError) -> StorePathError {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("no space left")
            || lower.contains("enospc")
            || lower.contains("disk full")
        {
            StorePathError::DiskSpace {
                required: 0,
                available: 0,
            }
        } else if lower.contains("database") || lower.contains("lock") {
            StorePathError::StoreDb(stderr.trim().to_string())
        } else if lower.contains("permission denied") || lower.contains("read-only") {
            StorePathError::StorePermissions(stderr.trim().to_string())
        } else if lower.contains("does not exist")
            || lower.contains("not valid")
            || lower.contains("invalid path")
            || lower.contains("not in the nix store")
            || lower.contains("does not exist in the")
        {
            StorePathError::NotFound(stderr.trim().to_string())
        } else {
            let trimmed = stderr.trim().to_string();
            match fallback {
                StorePathError::Nix(_) => StorePathError::Nix(trimmed),
                StorePathError::Import(_) => StorePathError::Import(trimmed),
                other => other,
            }
        }
    }

    async fn path_info_to_file(
        &self,
        root: &str,
        closure: bool,
    ) -> Result<PathBuf, StorePathError> {
        self.path_info_to_file_many(&[root.to_string()], closure)
            .await
    }

    async fn path_info_to_file_many(
        &self,
        roots: &[String],
        closure: bool,
    ) -> Result<PathBuf, StorePathError> {
        for root in roots {
            validate_nix_store_path(root)?;
        }
        let output_path = self.temp_path("path-info")?;
        let mut args = vec!["path-info".to_string(), "--json".into(), "--sigs".into()];
        if closure {
            args.push("--recursive".into());
        }
        args.extend(self.store_global_args());
        args.extend(roots.iter().cloned());
        let mut command = Command::new(&self.nix_bin);
        command.args(&args);
        command.kill_on_drop(true);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| StorePathError::Nix(format!("cannot launch nix: {error}")))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| StorePathError::Nix("nix path-info exposed no stdout".into()))?;
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut buffer).await;
            }
            buffer
        });
        let mut file = tokio::fs::File::create(&output_path)
            .await
            .map_err(|error| {
                StorePathError::Io(format!(
                    "cannot create path-info spool {}: {error}",
                    output_path.display()
                ))
            })?;
        let write_result = async {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = stdout.read(&mut buffer).await.map_err(|error| {
                    StorePathError::Io(format!("cannot read path-info: {error}"))
                })?;
                if read == 0 {
                    break;
                }
                file.write_all(&buffer[..read]).await.map_err(|error| {
                    StorePathError::Io(format!("cannot write path-info spool: {error}"))
                })?;
            }
            file.flush().await.map_err(|error| {
                StorePathError::Io(format!("cannot flush path-info spool: {error}"))
            })?;
            Ok::<(), StorePathError>(())
        }
        .await;
        drop(file);
        let status = child.wait().await.map_err(|error| {
            StorePathError::Nix(format!("cannot wait for nix path-info: {error}"))
        })?;
        let stderr = stderr_task.await.unwrap_or_default();
        if let Err(error) = write_result {
            let _ = tokio::fs::remove_file(&output_path).await;
            return Err(error);
        }
        if !status.success() {
            let _ = tokio::fs::remove_file(&output_path).await;
            let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(Self::classify_nix_error(
                &stderr,
                StorePathError::Nix("nix path-info failed".into()),
            ));
        }
        Ok(output_path)
    }

    fn parse_path_info_to_sorter(
        &self,
        output_path: &Path,
        limits: Option<&StorePathLimits>,
    ) -> Result<SortedSpool, StorePathError> {
        let mut sorter = ExternalSorter::new(&self.temp_dir, "closure", false);
        parse_path_info_file(output_path, limits, |metadata| {
            let json = serde_json::to_string(&metadata)
                .map_err(|error| StorePathError::Invalid(error.to_string()))?;
            sorter.push(format!("{}\t{json}", metadata.store_path))
        })?;
        sorter.finish()
    }

    /// Public helper for cache wrapper: collect path metadata (sorted by path)
    /// or closure metadata with streaming/spooled bounded memory.
    pub async fn collect_path_info(
        &self,
        root: &str,
        closure: bool,
        limits: Option<&StorePathLimits>,
    ) -> Result<Vec<StorePathMetadata>, StorePathError> {
        let output_path = self.path_info_to_file(root, closure).await?;
        let mut sorter = ExternalSorter::new(&self.temp_dir, "path-info", false);
        let parse_result = parse_path_info_file(&output_path, limits, |metadata| {
            let json = serde_json::to_string(&metadata)
                .map_err(|error| StorePathError::Invalid(error.to_string()))?;
            sorter.push(format!("{}\t{json}", metadata.store_path))
        });
        let _ = fs::remove_file(&output_path);
        parse_result?;
        let spool = sorter.finish()?;
        let mut reader = spool.open_reader()?;
        let mut metadata = Vec::new();
        while let Some(batch) = reader.next_batch(1024)? {
            for line in batch {
                let (_, json) = line.split_once('\t').ok_or_else(|| {
                    StorePathError::Invalid("corrupt path-info spool line".into())
                })?;
                let entry: StorePathMetadata = serde_json::from_str(json)
                    .map_err(|error| StorePathError::Invalid(error.to_string()))?;
                metadata.push(entry);
            }
        }
        spool.remove()?;
        Ok(metadata)
    }

    async fn query_path_metadata_opt(
        &self,
        path: &str,
    ) -> Result<Option<StorePathMetadata>, StorePathError> {
        validate_nix_store_path(path)?;
        let output_path = match self.path_info_to_file(path, false).await {
            Ok(path) => path,
            Err(StorePathError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut found = None;
        let mut parse_error = None;
        let parse_result = parse_path_info_file(&output_path, None, |metadata| {
            if metadata.store_path == path {
                found = Some(metadata.clone());
            }
            Ok(())
        });
        if let Err(error) = parse_result {
            parse_error = Some(error);
        }
        let _ = fs::remove_file(&output_path);
        if let Some(error) = parse_error {
            return Err(error);
        }
        Ok(found)
    }

    /// Exports raw NAR using pre-queried local metadata (cache wrapper).
    pub async fn export_nar_with_metadata(
        &self,
        metadata: &StorePathMetadata,
        destination: &Path,
        max_nar_bytes: u64,
    ) -> Result<ExportedNar, StorePathError> {
        metadata.validate()?;
        if max_nar_bytes > 0 && metadata.nar_size > max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "NAR size {} exceeds {}",
                metadata.nar_size, max_nar_bytes
            )));
        }
        let mut args = vec!["store".to_string(), "dump-path".into()];
        args.extend(self.store_global_args());
        args.push(metadata.store_path.clone());
        let mut command = Command::new(&self.nix_bin);
        command.args(&args);
        command.kill_on_drop(true);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            StorePathError::Nix(format!("cannot launch nix dump-path: {error}"))
        })?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| StorePathError::Nix("nix dump-path exposed no stdout".into()))?;
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut buffer).await;
            }
            buffer
        });
        let mut file = tokio::fs::File::create(destination)
            .await
            .map_err(|error| {
                StorePathError::Io(format!(
                    "cannot create NAR export {}: {error}",
                    destination.display()
                ))
            })?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut stream_failed: Option<StorePathError> = None;
        loop {
            match stdout.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    size = size.saturating_add(read as u64);
                    if max_nar_bytes > 0 && size > max_nar_bytes {
                        stream_failed = Some(StorePathError::Limit(format!(
                            "exported NAR exceeds {max_nar_bytes} bytes"
                        )));
                        break;
                    }
                    hasher.update(&buffer[..read]);
                    if let Err(error) = file.write_all(&buffer[..read]).await {
                        stream_failed = Some(StorePathError::Io(format!(
                            "cannot write NAR export: {error}"
                        )));
                        break;
                    }
                }
                Err(error) => {
                    stream_failed = Some(StorePathError::Io(format!(
                        "cannot read NAR export: {error}"
                    )));
                    break;
                }
            }
        }
        if stream_failed.is_none() {
            if let Err(error) = file.flush().await {
                stream_failed = Some(StorePathError::Io(format!(
                    "cannot flush NAR export: {error}"
                )));
            }
        }
        drop(file);
        if stream_failed.is_some() {
            let _ = child.kill().await;
        }
        let status = child.wait().await.map_err(|error| {
            StorePathError::Nix(format!("cannot wait for nix dump-path: {error}"))
        })?;
        let stderr = stderr_task.await.unwrap_or_default();
        if let Some(error) = stream_failed {
            let _ = fs::remove_file(destination);
            return Err(error);
        }
        if !status.success() {
            let _ = fs::remove_file(destination);
            let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(Self::classify_nix_error(
                &stderr,
                StorePathError::Nix(format!("nix dump-path failed for {}", metadata.store_path)),
            ));
        }
        let digest = hasher.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        let actual = NixSha256::from_bytes(bytes);
        if actual != metadata.nar_hash || size != metadata.nar_size {
            let _ = fs::remove_file(destination);
            return Err(StorePathError::HashMismatch {
                expected: format!("{} / {} bytes", metadata.nar_hash, metadata.nar_size),
                actual: format!("{actual} / {size} bytes"),
            });
        }
        let nar_limits = NarValidationLimits {
            max_nar_bytes,
            ..Default::default()
        };
        if let Err(error) = validate_nar_file_with_limits(destination, &nar_limits) {
            let _ = fs::remove_file(destination);
            return Err(error);
        }
        Ok(ExportedNar {
            nar_hash: actual,
            nar_size: size,
        })
    }

    /// Imports one verified raw NAR with explicit metadata, preserving Nix
    /// signatures and CA metadata in the Nix store DB.
    pub async fn import_nar_metadata(
        &self,
        nar_path: &Path,
        metadata: &StorePathMetadata,
        limits: &StorePathLimits,
    ) -> Result<StorePathImportOutcome, StorePathError> {
        metadata.validate_with_limits(limits)?;
        if let Some(local) = self.query_path_metadata_opt(&metadata.store_path).await? {
            if local.nar_hash == metadata.nar_hash && local.nar_size == metadata.nar_size {
                return Ok(StorePathImportOutcome {
                    store_path: metadata.store_path.clone(),
                    already_present: true,
                    gc_root: None,
                });
            }
            return Err(StorePathError::PathConflict(format!(
                "local store path {} has different NAR hash/size",
                metadata.store_path
            )));
        }
        let file_size = fs::metadata(nar_path)
            .map_err(|error| {
                StorePathError::Io(format!(
                    "cannot stat NAR file {}: {error}",
                    nar_path.display()
                ))
            })?
            .len();
        if file_size != metadata.nar_size {
            return Err(StorePathError::HashMismatch {
                expected: format!("{} bytes", metadata.nar_size),
                actual: format!("{file_size} bytes"),
            });
        }
        let hash = sha256_file(nar_path)?;
        if hash != metadata.nar_hash {
            return Err(StorePathError::HashMismatch {
                expected: metadata.nar_hash.to_narinfo(),
                actual: hash.to_narinfo(),
            });
        }
        let nar_limits = NarValidationLimits {
            max_nar_bytes: limits.max_nar_bytes,
            ..Default::default()
        };
        validate_nar_file_with_limits(nar_path, &nar_limits)?;
        if let Some(ca) = &metadata.ca {
            let binding = nod_domain::store_path::verify_store_path_ca_static(
                &metadata.store_path,
                &metadata.references,
                ca,
                metadata.nar_hash,
            )?;
            if binding.requires_content_proof() {
                let digest =
                    crate::store_path::nar::flat_content_digest_file(nar_path, &nar_limits)?
                        .ok_or_else(|| {
                            StorePathError::Invalid(
                                "flat/text content-addressed path NAR root must be a regular file"
                                    .into(),
                            )
                        })?;
                binding.verify_content_digest(digest)?;
            }
        }
        self.add_to_store_nar(nar_path, metadata).await?;
        let local = self
            .query_path_metadata_opt(&metadata.store_path)
            .await?
            .ok_or_else(|| {
                StorePathError::Import(format!(
                    "Nix import did not materialize {}",
                    metadata.store_path
                ))
            })?;
        if local.nar_hash != metadata.nar_hash || local.nar_size != metadata.nar_size {
            return Err(StorePathError::Import(format!(
                "imported path {} metadata mismatch",
                metadata.store_path
            )));
        }
        if local.references != metadata.references || local.deriver != metadata.deriver {
            return Err(StorePathError::Import(format!(
                "imported path {} references/deriver metadata not preserved",
                metadata.store_path
            )));
        }
        if local.ca != metadata.ca {
            return Err(StorePathError::Import(format!(
                "imported path {} CA metadata not preserved",
                metadata.store_path
            )));
        }
        for signature in &metadata.signatures {
            if !local.signatures.contains(signature) {
                return Err(StorePathError::Import(format!(
                    "imported path {} Nix signature not preserved",
                    metadata.store_path
                )));
            }
        }
        Ok(StorePathImportOutcome {
            store_path: metadata.store_path.clone(),
            already_present: false,
            gc_root: None,
        })
    }

    async fn add_to_store_nar(
        &self,
        nar_path: &Path,
        metadata: &StorePathMetadata,
    ) -> Result<(), StorePathError> {
        let mut command = Command::new(&self.nix_store_bin);
        command.args(self.store_global_args());
        command
            .arg("--serve")
            .arg("--write")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            StorePathError::Nix(format!("cannot launch nix-store --serve: {error}"))
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| StorePathError::Import("nix-store exposed no stdin".into()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| StorePathError::Import("nix-store exposed no stdout".into()))?;
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut buffer).await;
            }
            buffer
        });
        let write_result = async {
            write_u64(&mut stdin, SERVE_MAGIC_1).await?;
            let magic = read_u64(&mut stdout).await?;
            if magic != SERVE_MAGIC_2 {
                return Err(StorePathError::Protocol(
                    "nix-store --serve returned unexpected magic".into(),
                ));
            }
            let server_version = read_u64(&mut stdout).await?;
            let client_version = SERVE_PROTOCOL_VERSION.min(server_version);
            write_u64(&mut stdin, client_version).await?;
            write_u64(&mut stdin, SERVE_OP_ADD_TO_STORE_NAR).await?;
            write_string(&mut stdin, &metadata.store_path).await?;
            write_string(&mut stdin, metadata.deriver.as_deref().unwrap_or("")).await?;
            write_string(&mut stdin, &metadata.nar_hash.to_sri()).await?;
            write_u64(&mut stdin, metadata.references.len() as u64).await?;
            for reference in &metadata.references {
                write_string(&mut stdin, reference).await?;
            }
            write_u64(&mut stdin, to_unix_secs(nod_domain::time::now())).await?;
            write_u64(&mut stdin, metadata.nar_size).await?;
            write_u64(&mut stdin, 0).await?; // ultimate = false
            write_u64(&mut stdin, metadata.signatures.len() as u64).await?;
            for signature in &metadata.signatures {
                write_string(&mut stdin, signature).await?;
            }
            write_string(&mut stdin, metadata.ca.as_deref().unwrap_or("")).await?;
            let mut file = tokio::fs::File::open(nar_path).await.map_err(|error| {
                StorePathError::Io(format!(
                    "cannot open NAR import source {}: {error}",
                    nar_path.display()
                ))
            })?;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = file.read(&mut buffer).await.map_err(|error| {
                    StorePathError::Io(format!("cannot read NAR import source: {error}"))
                })?;
                if read == 0 {
                    break;
                }
                stdin.write_all(&buffer[..read]).await.map_err(|error| {
                    StorePathError::Import(format!("cannot stream NAR to nix-store: {error}"))
                })?;
            }
            stdin.flush().await.map_err(|error| {
                StorePathError::Import(format!("cannot flush NAR import stream: {error}"))
            })?;
            drop(stdin);
            let result = read_u64(&mut stdout).await?;
            if result != 1 {
                return Err(StorePathError::Import(format!(
                    "nix-store AddToStoreNar returned status {result}"
                )));
            }
            Ok::<(), StorePathError>(())
        }
        .await;
        let wait_result = child.wait().await;
        let stderr = stderr_task.await.unwrap_or_default();
        if let Err(error) = write_result {
            let stderr_text = String::from_utf8_lossy(&stderr).trim().to_string();
            if matches!(error, StorePathError::Import(_) | StorePathError::Nix(_))
                && !stderr_text.is_empty()
            {
                return Err(Self::classify_nix_error(
                    &stderr_text,
                    StorePathError::Import(format!("{error}")),
                ));
            }
            return Err(error);
        }
        let status = wait_result.map_err(|error| {
            StorePathError::Import(format!("cannot wait for nix-store: {error}"))
        })?;
        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(Self::classify_nix_error(
                &stderr_text,
                StorePathError::Import(format!("nix-store import failed: {stderr_text}")),
            ));
        }
        Ok(())
    }
}

async fn write_u64(
    writer: &mut tokio::process::ChildStdin,
    value: u64,
) -> Result<(), StorePathError> {
    writer
        .write_all(&value.to_le_bytes())
        .await
        .map_err(|error| StorePathError::Import(format!("cannot write import stream: {error}")))
}

async fn read_u64(reader: &mut tokio::process::ChildStdout) -> Result<u64, StorePathError> {
    let mut bytes = [0u8; 8];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(|error| StorePathError::Import(format!("cannot read import response: {error}")))?;
    Ok(u64::from_le_bytes(bytes))
}

async fn write_string(
    writer: &mut tokio::process::ChildStdin,
    value: &str,
) -> Result<(), StorePathError> {
    let bytes = value.as_bytes();
    write_u64(writer, bytes.len() as u64).await?;
    writer.write_all(bytes).await.map_err(|error| {
        StorePathError::Import(format!("cannot write import metadata: {error}"))
    })?;
    let padding = (8 - (bytes.len() % 8)) % 8;
    if padding > 0 {
        writer
            .write_all(&vec![0u8; padding])
            .await
            .map_err(|error| {
                StorePathError::Import(format!("cannot write import metadata padding: {error}"))
            })?;
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<NixSha256, StorePathError> {
    let mut file = File::open(path)
        .map_err(|error| StorePathError::Io(format!("cannot open {}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            StorePathError::Io(format!("cannot read {}: {error}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Ok(NixSha256::from_bytes(bytes))
}

fn normalize_store_path(raw: &str, store_dir: &str) -> String {
    if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("{}/{}", store_dir.trim_end_matches('/'), raw)
    }
}

struct ParserState<'a> {
    store_dir: String,
    limits: Option<&'a StorePathLimits>,
    sink: &'a mut dyn FnMut(StorePathMetadata) -> Result<(), StorePathError>,
    count: u64,
}

fn parse_entry_value(
    state: &mut ParserState<'_>,
    value: &Value,
    raw_path: Option<&str>,
) -> Result<(), StorePathError> {
    if value.is_null() {
        return Ok(());
    }
    let Some(object) = value.as_object() else {
        return Err(StorePathError::Invalid(
            "nix path-info entry is not a JSON object".into(),
        ));
    };
    if object.get("valid").and_then(Value::as_bool) == Some(false) {
        return Ok(());
    }
    let raw_path = match raw_path {
        Some(path) => path.to_string(),
        None => object
            .get("path")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| StorePathError::Invalid("path-info entry missing path".into()))?,
    };
    let store_path = normalize_store_path(&raw_path, &state.store_dir);
    validate_nix_store_path(&store_path)?;
    let reference_values: Vec<String> = object
        .get("references")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|reference| normalize_store_path(reference, &state.store_dir))
                .collect()
        })
        .unwrap_or_default();
    let mut references = reference_values;
    references.sort();
    references.dedup();
    if let Some(limits) = state.limits {
        if references.len() > limits.max_references_per_path {
            return Err(StorePathError::Limit(format!(
                "path-info references exceed {} per-path limit",
                limits.max_references_per_path
            )));
        }
    }
    let deriver = object
        .get("deriver")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "unknown-deriver")
        .map(|value| normalize_store_path(value, &state.store_dir));
    let nar_hash_raw = object
        .get("narHash")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            StorePathError::Invalid(format!(
                "path-info entry for {store_path} is missing narHash"
            ))
        })?;
    let nar_hash =
        NixSha256::parse_sri(nar_hash_raw).or_else(|_| NixSha256::parse_narinfo(nar_hash_raw))?;
    let nar_size = object
        .get("narSize")
        .and_then(Value::as_u64)
        .filter(|size| *size > 0)
        .ok_or_else(|| {
            StorePathError::Invalid(format!(
                "path-info entry for {store_path} is missing narSize"
            ))
        })?;
    let mut signatures: Vec<String> = object
        .get("signatures")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    signatures.sort();
    signatures.dedup();
    let ca = object
        .get("ca")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ca) = &ca {
        validate_ca_field(ca)?;
    }
    let metadata = StorePathMetadata {
        store_path,
        nar_hash,
        nar_size,
        references,
        deriver,
        ca,
        signatures,
    };
    match state.limits {
        Some(limits) => metadata.validate_with_limits(limits)?,
        None => metadata.validate()?,
    }
    if let Some(limits) = state.limits {
        if state.count >= limits.max_closure_paths as u64 {
            return Err(StorePathError::Limit(format!(
                "path-info output exceeds {} closure paths",
                limits.max_closure_paths
            )));
        }
    }
    state.count = state.count.saturating_add(1);
    (state.sink)(metadata)
}

struct InfoMapSeed<'a, 'b> {
    state: &'b mut ParserState<'a>,
}

impl<'de, 'a, 'b> DeserializeSeed<'de> for InfoMapSeed<'a, 'b> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(InfoMapVisitor { state: self.state })
    }
}

struct InfoMapVisitor<'a, 'b> {
    state: &'b mut ParserState<'a>,
}

impl<'de, 'a, 'b> Visitor<'de> for InfoMapVisitor<'a, 'b> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("nix path-info info map")
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            let value: Value = map.next_value()?;
            let full_raw = if key.starts_with('/') {
                key
            } else {
                format!("{}/{}", self.state.store_dir.trim_end_matches('/'), key)
            };
            if let Err(error) = parse_entry_value(self.state, &value, Some(&full_raw)) {
                return Err(de::Error::custom(error.to_string()));
            }
        }
        Ok(())
    }
}

struct TopVisitor<'a, 'b> {
    state: &'b mut ParserState<'a>,
}

impl<'de, 'a, 'b> Visitor<'de> for TopVisitor<'a, 'b> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("nix path-info JSON output")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(value) = seq.next_element::<Value>()? {
            if let Err(error) = parse_entry_value(self.state, &value, None) {
                return Err(de::Error::custom(error.to_string()));
            }
        }
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            if key == "storeDir" {
                let value: Value = map.next_value()?;
                if let Some(dir) = value.as_str() {
                    self.state.store_dir = dir.trim_end_matches('/').to_string();
                }
            } else if key == "info" {
                map.next_value_seed(InfoMapSeed { state: self.state })?;
            } else if key.starts_with('/') {
                let value: Value = map.next_value()?;
                if let Err(error) = parse_entry_value(self.state, &value, Some(&key)) {
                    return Err(de::Error::custom(error.to_string()));
                }
            } else {
                let _: Value = map.next_value()?;
            }
        }
        Ok(())
    }
}

/// Parses `nix path-info --json --sigs` output (Lix array, Nix 2.33 object
/// formats) from a file with bounded memory, invoking `on_entry` per valid
/// metadata entry.
pub fn parse_path_info_file<F>(
    path: &Path,
    limits: Option<&StorePathLimits>,
    mut on_entry: F,
) -> Result<u64, StorePathError>
where
    F: FnMut(StorePathMetadata) -> Result<(), StorePathError>,
{
    let file = File::open(path).map_err(|error| {
        StorePathError::Io(format!(
            "cannot open path-info output {}: {error}",
            path.display()
        ))
    })?;
    let reader = BufReader::new(file);
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let mut state = ParserState {
        store_dir: "/nix/store".to_string(),
        limits,
        sink: &mut on_entry,
        count: 0,
    };
    deserializer
        .deserialize_any(TopVisitor { state: &mut state })
        .map_err(|error| {
            StorePathError::Invalid(format!("cannot parse nix path-info output: {error}"))
        })?;
    deserializer
        .end()
        .map_err(|error| StorePathError::Invalid(format!("trailing path-info JSON: {error}")))?;
    Ok(state.count)
}

struct SpoolClosureStream {
    spool: SortedSpool,
    reader: Option<SortedSpoolReader>,
    root: String,
    root_seen: bool,
    last_path: Option<String>,
    limits: StorePathLimits,
    closed: bool,
}

#[async_trait]
impl StoreClosureStream for SpoolClosureStream {
    async fn next_batch(
        &mut self,
        max_entries: usize,
    ) -> Result<Option<Vec<StoreClosureEntry>>, StorePathError> {
        if self.closed {
            return Ok(None);
        }
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| StorePathError::Invalid("closure spool is closed".into()))?;
        let Some(lines) = reader.next_batch(max_entries.max(1))? else {
            if !self.root_seen {
                return Err(StorePathError::Closure(format!(
                    "root `{}` is missing from nix path-info output",
                    self.root
                )));
            }
            return Ok(None);
        };
        let mut entries = Vec::with_capacity(lines.len());
        for line in lines {
            let (_, json) = line
                .split_once('\t')
                .ok_or_else(|| StorePathError::Invalid("corrupt closure spool line".into()))?;
            let metadata: StorePathMetadata = serde_json::from_str(json)
                .map_err(|error| StorePathError::Invalid(error.to_string()))?;
            if let Some(last) = &self.last_path {
                if metadata.store_path.as_str() <= last.as_str() {
                    return Err(StorePathError::Invalid(
                        "path-info output contains duplicate or unsorted store paths".into(),
                    ));
                }
            }
            let entry = metadata.to_closure_entry();
            entry.validate(&self.limits)?;
            if entry.path == self.root {
                self.root_seen = true;
            }
            self.last_path = Some(entry.path.clone());
            entries.push(entry);
        }
        Ok(Some(entries))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.reader = None;
        let spool = std::mem::replace(&mut self.spool, SortedSpool::empty());
        spool.remove()
    }
}

struct SpoolPathListStream {
    spool: SortedSpool,
    reader: Option<SortedSpoolReader>,
    closed: bool,
}

#[async_trait]
impl StorePathListStream for SpoolPathListStream {
    async fn next_batch(
        &mut self,
        max_entries: usize,
    ) -> Result<Option<Vec<String>>, StorePathError> {
        if self.closed {
            return Ok(None);
        }
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| StorePathError::Invalid("requisites spool is closed".into()))?;
        reader.next_batch(max_entries.max(1))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.reader = None;
        let spool = std::mem::replace(&mut self.spool, SortedSpool::empty());
        spool.remove()
    }
}

#[async_trait]
impl StorePathNixPort for LocalStorePathNix {
    async fn query_path_metadata(&self, path: &str) -> Result<StorePathMetadata, StorePathError> {
        validate_nix_store_path(path)?;
        self.query_path_metadata_opt(path)
            .await?
            .ok_or_else(|| StorePathError::NotFound(path.to_string()))
    }

    async fn query_closure(
        &self,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StoreClosureStream>, StorePathError> {
        limits.validate()?;
        validate_nix_store_path(root)?;
        let output_path = self.path_info_to_file(root, true).await?;
        let spool_result = self.parse_path_info_to_sorter(&output_path, Some(limits));
        let _ = fs::remove_file(&output_path);
        let spool = spool_result?;
        let reader = spool.open_reader()?;
        Ok(Box::new(SpoolClosureStream {
            spool,
            reader: Some(reader),
            root: root.to_string(),
            root_seen: false,
            last_path: None,
            limits: limits.clone(),
            closed: false,
        }))
    }

    async fn query_requisites(
        &self,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathListStream>, StorePathError> {
        limits.validate()?;
        validate_nix_store_path(root)?;
        self.ensure_temp_dir()?;
        let args = vec![
            "--query".to_string(),
            "--requisites".into(),
            root.to_string(),
        ];
        let mut command = Command::new(&self.nix_store_bin);
        command.args(self.store_global_args());
        command.args(&args);
        command.kill_on_drop(true);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| StorePathError::Nix(format!("cannot launch nix-store: {error}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| StorePathError::Nix("nix-store exposed no stdout".into()))?;
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut buffer).await;
            }
            buffer
        });
        let mut sorter = ExternalSorter::new(&self.temp_dir, "requisites", true);
        let reader = tokio::io::BufReader::new(stdout);
        let mut lines = reader.lines();
        let max_paths = limits.max_closure_paths;
        let mut count = 0usize;
        let mut read_error: Option<StorePathError> = None;
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Err(error) = validate_nix_store_path(line) {
                        read_error = Some(error);
                        break;
                    }
                    count += 1;
                    if count > max_paths {
                        read_error = Some(StorePathError::Limit(format!(
                            "requisites exceed {max_paths} paths"
                        )));
                        break;
                    }
                    if let Err(error) = sorter.push(line.to_string()) {
                        read_error = Some(error);
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    read_error = Some(StorePathError::Io(format!(
                        "cannot read requisites: {error}"
                    )));
                    break;
                }
            }
        }
        if read_error.is_some() {
            let _ = child.kill().await;
        }
        let status = child
            .wait()
            .await
            .map_err(|error| StorePathError::Nix(format!("cannot wait for nix-store: {error}")))?;
        let stderr = stderr_task.await.unwrap_or_default();
        if let Some(error) = read_error {
            return Err(error);
        }
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(Self::classify_nix_error(
                &stderr,
                StorePathError::Nix(format!("nix-store --query --requisites failed for {root}")),
            ));
        }
        let spool = sorter.finish()?;
        let reader = spool.open_reader()?;
        Ok(Box::new(SpoolPathListStream {
            spool,
            reader: Some(reader),
            closed: false,
        }))
    }

    async fn export_nar(
        &self,
        path: &str,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<ExportedNar, StorePathError> {
        limits.validate()?;
        validate_nix_store_path(path)?;
        let metadata = self.query_path_metadata(path).await?;
        metadata.validate_with_limits(limits)?;
        self.export_nar_with_metadata(&metadata, destination, limits.max_nar_bytes)
            .await
    }

    async fn import_nar(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        limits: &StorePathLimits,
    ) -> Result<StorePathImportOutcome, StorePathError> {
        limits.validate()?;
        manifest.validate(limits)?;
        let metadata = StorePathMetadata {
            store_path: manifest.store_path.clone(),
            nar_hash: manifest.nar_hash,
            nar_size: manifest.nar_size,
            references: manifest.references.clone(),
            deriver: manifest.deriver.clone(),
            ca: manifest.ca.clone(),
            signatures: manifest.sigs.clone(),
        };
        metadata.validate_with_limits(limits)?;
        self.import_nar_metadata(nar_path, &metadata, limits).await
    }

    async fn validate_nar_file(
        &self,
        nar_path: &Path,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError> {
        limits.validate()?;
        let path = nar_path.to_path_buf();
        let max_nar_bytes = limits.max_nar_bytes;
        tokio::task::spawn_blocking(move || {
            let nar_limits = NarValidationLimits {
                max_nar_bytes,
                ..Default::default()
            };
            validate_nar_file_with_limits(&path, &nar_limits)
        })
        .await
        .map_err(|error| StorePathError::Io(format!("NAR validation task failed: {error}")))?
    }

    async fn flat_nar_content_digest(
        &self,
        nar_path: &Path,
        limits: &StorePathLimits,
    ) -> Result<Option<NixSha256>, StorePathError> {
        limits.validate()?;
        let path = nar_path.to_path_buf();
        let max_nar_bytes = limits.max_nar_bytes;
        tokio::task::spawn_blocking(move || {
            let nar_limits = NarValidationLimits {
                max_nar_bytes,
                ..Default::default()
            };
            crate::store_path::nar::flat_content_digest_file(&path, &nar_limits)
        })
        .await
        .map_err(|error| StorePathError::Io(format!("NAR validation task failed: {error}")))?
    }

    async fn chunk_nar_file(
        &self,
        nar_path: &Path,
        chunking: &ChunkingSpec,
        limits: &StorePathLimits,
    ) -> Result<Vec<NarChunk>, StorePathError> {
        chunking.validate()?;
        limits.validate()?;
        let nar_path = nar_path.to_path_buf();
        let spec = *chunking;
        let limits = limits.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<NarChunk>, StorePathError> {
            let file = File::open(&nar_path).map_err(|error| {
                StorePathError::Io(format!(
                    "cannot open NAR {} for chunking: {error}",
                    nar_path.display()
                ))
            })?;
            let mut reader =
                crate::store_path::chunking::FastCdcReader::new(BufReader::new(file), spec);
            let mut chunks = Vec::new();
            let mut offset = 0u64;
            while let Some(data) = reader
                .next_chunk()
                .map_err(|error| StorePathError::Io(format!("cannot chunk NAR: {error}")))?
            {
                if chunks.len() >= limits.max_chunks {
                    return Err(StorePathError::Limit(format!(
                        "chunk count exceeds max_chunks {}",
                        limits.max_chunks
                    )));
                }
                let raw_len = data.len() as u64;
                if raw_len == 0 || raw_len > limits.normalized_chunk_bytes() {
                    return Err(StorePathError::Limit(format!(
                        "chunk length {raw_len} exceeds max_chunk_bytes {}",
                        limits.normalized_chunk_bytes()
                    )));
                }
                chunks.push(NarChunk {
                    content_hash: nod_domain::artifact::ArtifactHash::of_bytes(&data),
                    offset,
                    raw_len,
                });
                offset = offset
                    .checked_add(raw_len)
                    .ok_or_else(|| StorePathError::Limit("NAR chunk offset overflow".into()))?;
            }
            Ok(chunks)
        })
        .await
        .map_err(|error| StorePathError::Io(format!("chunking task failed: {error}")))?
    }

    async fn path_validity(
        &self,
        path: &str,
        expected: &StoreClosureEntry,
    ) -> Result<StorePathValidity, StorePathError> {
        validate_nix_store_path(path)?;
        match self.query_path_metadata_opt(path).await {
            Ok(Some(metadata)) => {
                if metadata.nar_hash == expected.nar_hash && metadata.nar_size == expected.nar_size
                {
                    Ok(StorePathValidity::Valid)
                } else {
                    Ok(StorePathValidity::Conflict)
                }
            }
            Ok(None) | Err(StorePathError::NotFound(_)) => Ok(StorePathValidity::Missing),
            Err(StorePathError::Invalid(_)) | Err(StorePathError::Path(_)) => {
                Ok(StorePathValidity::Invalid)
            }
            Err(error) => Err(error),
        }
    }

    async fn classify_paths_batch(
        &self,
        entries: &[StoreClosureEntry],
    ) -> Result<Vec<StorePathValidity>, StorePathError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut paths = Vec::with_capacity(entries.len());
        for entry in entries {
            validate_nix_store_path(&entry.path)?;
            if seen.insert(entry.path.clone()) {
                paths.push(entry.path.clone());
            }
        }
        let output_path = self.path_info_to_file_many(&paths, false).await?;
        let mut metadata_by_path: BTreeMap<String, StorePathMetadata> = BTreeMap::new();
        let parse_result = parse_path_info_file(&output_path, None, |metadata| {
            metadata_by_path.insert(metadata.store_path.clone(), metadata);
            Ok(())
        });
        let _ = fs::remove_file(&output_path);
        parse_result?;
        let mut outcomes = Vec::with_capacity(entries.len());
        for entry in entries {
            let outcome = match metadata_by_path.get(&entry.path) {
                Some(metadata)
                    if metadata.nar_hash == entry.nar_hash
                        && metadata.nar_size == entry.nar_size =>
                {
                    StorePathValidity::Valid
                }
                Some(_) => StorePathValidity::Conflict,
                None => StorePathValidity::Missing,
            };
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), StorePathError> {
        let limits = StorePathLimits::default();
        let mut expected: Vec<String> = expected_paths.to_vec();
        expected.sort();
        expected.dedup();
        let mut stream = self.query_requisites(root, &limits).await?;
        let mut index = 0usize;
        let mut missing = 0usize;
        let mut extra = 0usize;
        while let Some(batch) = stream.next_batch(1024).await? {
            for path in batch {
                if index >= expected.len() {
                    extra += 1;
                } else if expected[index] == path {
                    index += 1;
                } else if expected[index] < path {
                    while index < expected.len() && expected[index] < path {
                        missing += 1;
                        index += 1;
                    }
                    if index < expected.len() && expected[index] == path {
                        index += 1;
                    } else {
                        extra += 1;
                    }
                } else {
                    extra += 1;
                }
            }
        }
        missing += expected.len().saturating_sub(index);
        let _ = stream.close().await;
        if missing > 0 || extra > 0 {
            return Err(StorePathError::Closure(format!(
                "local Nix closure for {root} does not match expected closure (missing {missing}, extra {extra})"
            )));
        }
        Ok(())
    }

    async fn available_bytes(&self) -> Result<u64, StorePathError> {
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
        let c_path = std::ffi::CString::new(probe.as_os_str().as_bytes())
            .map_err(|_| StorePathError::Io("store path contains NUL bytes".into()))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if result != 0 {
            return Err(StorePathError::Io(format!(
                "cannot stat filesystem for {}: {}",
                probe.display(),
                std::io::Error::last_os_error()
            )));
        }
        Ok((stat.f_frsize as u64).saturating_mul(stat.f_bavail as u64))
    }

    fn store_root_label(&self) -> Option<String> {
        self.store_root
            .as_ref()
            .map(|path| path.display().to_string())
    }
}

#[async_trait]
impl StorePathGcLeasePort for LocalStorePathNix {
    async fn register_export_lease(
        &self,
        store_path: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        self.gc_roots.register_export_lease(store_path).await
    }

    async fn register_import_lease(
        &self,
        store_paths: &[String],
        owner: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        self.gc_roots
            .register_import_lease(store_paths, owner)
            .await
    }

    async fn release_lease(&self, lease: &StorePathGcLease) -> Result<(), StorePathError> {
        self.gc_roots.release_lease(lease).await
    }

    async fn register_persistent_root(&self, root: &str) -> Result<String, StorePathError> {
        self.gc_roots.register_persistent_root(root).await
    }

    async fn cleanup_stale_leases(&self) -> Result<u64, StorePathError> {
        self.gc_roots.cleanup_stale_leases().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_error_classification_maps_enospc_and_database_locks() {
        assert!(matches!(
            LocalStorePathNix::classify_nix_error(
                "error: writing to file: No space left on device",
                StorePathError::Nix("fallback".into()),
            ),
            StorePathError::DiskSpace { .. }
        ));
        assert!(matches!(
            LocalStorePathNix::classify_nix_error(
                "error: SQLite database is busy",
                StorePathError::Nix("fallback".into()),
            ),
            StorePathError::StoreDb(_)
        ));
    }

    fn parse_raw(raw: &str) -> Result<Vec<StorePathMetadata>, StorePathError> {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("path-info.json");
        fs::write(&path, raw).unwrap();
        let mut entries = Vec::new();
        parse_path_info_file(&path, None, |metadata| {
            entries.push(metadata);
            Ok(())
        })?;
        Ok(entries)
    }

    #[test]
    fn parses_lix_array_and_nix_233_object_shapes() {
        let base = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
        let nar_hash = NixSha256::of_bytes(b"nar");
        let ca = format!("fixed:r:{}", nar_hash.to_narinfo());
        let root = nod_domain::store_path::derive_ca_store_path(
            &ca,
            "root",
            std::slice::from_ref(&base.to_string()),
            nar_hash,
        )
        .unwrap();
        let array = serde_json::json!([
            {
                "path": base,
                "narHash": "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
                "narSize": 10,
                "references": [],
                "signatures": []
            },
            {
                "path": root,
                "narHash": nar_hash.to_sri(),
                "narSize": 20,
                "references": [base],
                "deriver": "unknown-deriver",
                "signatures": [],
                "ca": ca
            },
            {"path": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-gone", "valid": false}
        ])
        .to_string();
        let parsed = parse_raw(&array).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].store_path, root);
        assert_eq!(parsed[1].references, vec![base.to_string()]);
        assert_eq!(parsed[1].deriver, None);
        assert_eq!(parsed[1].ca.as_deref(), Some(ca.as_str()));

        let base_name = "0123456789abcdfghijklmnpqrsvwxyz-base";
        let root_name = root.strip_prefix("/nix/store/").unwrap();
        let format2 = serde_json::json!({
            "storeDir": "/nix/store",
            "version": 2,
            "info": {
                base_name: {
                    "narHash": "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
                    "narSize": 10,
                    "references": [],
                    "signatures": []
                },
                root_name: {
                    "narHash": nar_hash.to_sri(),
                    "narSize": 20,
                    "references": [base],
                    "ca": ca
                }
            }
        })
        .to_string();
        let parsed = parse_raw(&format2).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().any(|entry| entry.store_path == base));
        assert!(parsed.iter().any(|entry| entry.store_path == root));

        let format1 = serde_json::json!({
            base: {
                "narHash": "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
                "narSize": 10,
                "references": [],
                "signatures": []
            }
        })
        .to_string();
        let parsed = parse_raw(&format1).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].store_path, base);
    }

    #[test]
    fn malformed_path_info_output_fails_closed() {
        assert!(parse_raw("not json").is_err());
        assert!(parse_raw(
            r#"[{"path":"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-x","narSize":1}]"#
        )
        .is_err());
        assert!(parse_raw(
            r#"[{"path":"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-x","narHash":"sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=","narSize":1,"references":["../escape"]}]"#
        )
        .is_err());
        assert!(parse_raw(
            r#"[{"path":"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-x","narHash":"sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=","narSize":1,"ca":"invalid"}]"#
        )
        .is_err());
    }
}
