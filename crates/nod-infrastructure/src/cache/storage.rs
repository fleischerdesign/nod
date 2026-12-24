//! Local filesystem cache storage: sharded content-addressed chunks,
//! manifest objects, seekable HTTP variants, staging/temporary files and
//! atomic writes with shared state permissions (`2770` dirs, `0660` files).
//!
//! All paths are derived from validated hashes/namespaces; client-provided
//! file names never become filesystem components. Chunk objects are written
//! temp+fsync+atomic-rename and verified on read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

use nod_domain::artifact::{nix_base32_encode, ArtifactError, ArtifactHash};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::peer::CacheNarScan;
use nod_domain::errors::NodError;
use nod_domain::ports::cache::{CacheDataPort, CacheNarIngestRequest, CacheStoragePort};

use crate::cache::compression::{
    compress_bytes, decompress_bytes, decompress_file_to_path, validate_level, DEFAULT_ZSTD_LEVEL,
};
use crate::cache::fastcdc::FastCdcReader;
use crate::cache::nar::validate_nar_file;
use crate::state::shared::ensure_shared_dir;

const SHARED_FILE_MODE: u32 = 0o660;

fn storage_error(context: &str, error: impl std::fmt::Display) -> NodError {
    NodError::artifact("cache.io", format!("{context}: {error}"))
}

pub(crate) fn write_atomic_shared_bytes(path: &Path, bytes: &[u8]) -> Result<(), NodError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_shared_dir(parent).map_err(|error| storage_error("cannot create directory", error))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("object");
    let temp = parent.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| -> Result<(), NodError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode_private()
            .open(&temp)
            .map_err(|error| storage_error("cannot create temporary file", error))?;
        file.write_all(bytes)
            .map_err(|error| storage_error("cannot write temporary file", error))?;
        file.flush()
            .map_err(|error| storage_error("cannot flush temporary file", error))?;
        file.sync_all()
            .map_err(|error| storage_error("cannot fsync temporary file", error))?;
        set_shared_permissions(&temp)?;
        drop(file);
        fs::rename(&temp, path).map_err(|error| storage_error("cannot rename atomic file", error))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

trait OpenOptionsModeExt {
    fn mode_private(&mut self) -> &mut Self;
}

impl OpenOptionsModeExt for OpenOptions {
    fn mode_private(&mut self) -> &mut Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            self.mode(0o600);
        }
        self
    }
}

pub(crate) fn set_shared_permissions(path: &Path) -> Result<(), NodError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(SHARED_FILE_MODE))
            .map_err(|error| storage_error("cannot set shared permissions", error))?;
        // Best effort group inheritance from parent directory.
        if let Some(parent) = path.parent() {
            if let Ok(metadata) = fs::metadata(parent) {
                use std::os::unix::ffi::OsStrExt;
                use std::os::unix::fs::MetadataExt;
                if let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
                    unsafe {
                        libc::chown(c_path.as_ptr(), u32::MAX, metadata.gid());
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<(NixSha256, u64), NodError> {
    let mut file = File::open(path)
        .map_err(|error| storage_error(&format!("cannot open {}", path.display()), error))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| storage_error("cannot read file", error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as u64);
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Ok((NixSha256::from_bytes(bytes), total))
}

fn parse_codec_tag(tag: &str) -> Option<(CacheCompression, Option<i32>)> {
    if tag == "none" {
        return Some((CacheCompression::None, None));
    }
    if tag == "zstd" {
        return Some((CacheCompression::Zstd, None));
    }
    let level = tag.strip_prefix("zstd-")?.parse::<i32>().ok()?;
    Some((CacheCompression::Zstd, Some(level)))
}

pub(crate) fn cleanup_files_recursive(dir: &Path) -> Result<(), NodError> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|error| storage_error("cannot read temporary directory", error))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            cleanup_files_recursive(&path)?;
            let _ = fs::remove_dir(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn cleanup_temp_markers(dir: &Path) -> Result<(), NodError> {
    if !dir.exists() {
        return Ok(());
    }
    let entries =
        fs::read_dir(dir).map_err(|error| storage_error("cannot scan cache directory", error))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            cleanup_temp_markers(&path)?;
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(".tmp-"))
        {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

/// Local content-addressed cache storage adapter.
pub struct LocalCacheStorage {
    root: PathBuf,
    tmp_dir: PathBuf,
    staging_dir: PathBuf,
    variant_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl std::fmt::Debug for LocalCacheStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCacheStorage")
            .field("root", &self.root)
            .finish()
    }
}

impl LocalCacheStorage {
    /// Opens or creates the local cache storage under `root` and cleans stale
    /// temporary/staging files.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, NodError> {
        let root = root.into();
        for dir in [
            root.clone(),
            root.join("chunks"),
            root.join("manifests"),
            root.join("variants"),
            root.join("tmp"),
            root.join("staging"),
        ] {
            ensure_shared_dir(&dir).map_err(|error| {
                storage_error(
                    &format!("cannot create cache directory {}", dir.display()),
                    error,
                )
            })?;
        }
        let storage = Self {
            tmp_dir: root.join("tmp"),
            staging_dir: root.join("staging"),
            root,
            variant_locks: Mutex::new(HashMap::new()),
        };
        storage.cleanup_tmp_sync()?;
        cleanup_temp_markers(&storage.root)?;
        Ok(storage)
    }

    /// Root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn scope_key(pool: ChunkPoolMode, namespace: &CacheNamespace) -> String {
        pool.scope_key(namespace)
    }

    fn ns_scope(namespace: &CacheNamespace) -> String {
        format!("ns-{}", namespace.as_str())
    }

    fn chunk_path(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> PathBuf {
        let hash = encoding.encoded_hash.to_hex();
        self.root
            .join("chunks")
            .join(Self::scope_key(pool, namespace))
            .join(&hash[..2])
            .join(format!("{hash}.{}", encoding.codec_tag()))
    }

    fn manifest_path(&self, namespace: &CacheNamespace, manifest_hash: &ArtifactHash) -> PathBuf {
        let hash = manifest_hash.to_hex();
        self.root
            .join("manifests")
            .join(Self::ns_scope(namespace))
            .join(&hash[..2])
            .join(format!("{hash}.json"))
    }

    fn variant_dir(&self, namespace: &CacheNamespace, nar_hash: &NixSha256) -> PathBuf {
        let encoded = nar_hash.to_narinfo();
        let base = encoded.strip_prefix("sha256:").unwrap_or(&encoded);
        self.root
            .join("variants")
            .join(Self::ns_scope(namespace))
            .join(base)
    }

    fn variant_stem(compression: CacheCompression, level: Option<i32>) -> String {
        match (compression, level) {
            (CacheCompression::None, _) => "none".to_string(),
            (CacheCompression::Zstd, Some(level)) => format!("zstd-{level}"),
            (CacheCompression::Zstd, None) => "zstd".to_string(),
        }
    }

    fn variant_paths(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> (PathBuf, PathBuf) {
        let dir = self.variant_dir(namespace, &variant.nar_hash);
        let stem = Self::variant_stem(variant.compression, variant.level);
        (
            dir.join(format!("{stem}.variant")),
            dir.join(format!("{stem}.variant.json")),
        )
    }

    /// Path of a variant file for HTTP streaming/Range serving.
    pub fn variant_file_path(&self, namespace: &CacheNamespace, variant: &NarVariant) -> PathBuf {
        self.variant_paths(namespace, variant).0
    }

    fn put_encoded_chunk_sync(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        data: &[u8],
    ) -> Result<bool, NodError> {
        if data.len() as u64 != encoding.encoded_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", encoding.encoded_len),
                actual: format!("{} bytes", data.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(data);
        if actual != encoding.encoded_hash {
            return Err(ArtifactError::HashMismatch {
                expected: encoding.encoded_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        let path = self.chunk_path(namespace, pool, encoding);
        if path.is_file() {
            return Ok(false);
        }
        write_atomic_shared_bytes(&path, data)?;
        Ok(true)
    }

    fn get_encoded_chunk_sync(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        let path = self.chunk_path(namespace, pool, encoding);
        let bytes = fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                NodError::artifact(
                    "cache.missing_chunk",
                    format!("chunk object {} is missing", encoding.encoded_hash),
                )
            } else {
                storage_error("cannot read chunk object", error)
            }
        })?;
        if bytes.len() as u64 > max_bytes || bytes.len() as u64 != encoding.encoded_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", encoding.encoded_len),
                actual: format!("{} bytes", bytes.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&bytes);
        if actual != encoding.encoded_hash {
            return Err(ArtifactError::HashMismatch {
                expected: encoding.encoded_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(bytes)
    }

    fn read_chunk_raw_sync(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        record: &ChunkRecord,
    ) -> Result<Vec<u8>, NodError> {
        let encoding = record.encodings.first().ok_or_else(|| {
            NodError::artifact("cache.missing_chunk", "chunk record has no encodings")
        })?;
        let encoded =
            self.get_encoded_chunk_sync(namespace, pool, encoding, encoding.encoded_len)?;
        let raw = decompress_bytes(encoding.codec, &encoded, record.raw_len.saturating_add(1))?;
        if raw.len() as u64 != record.raw_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} raw bytes", record.raw_len),
                actual: format!("{} raw bytes", raw.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&raw);
        if actual != record.content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: record.content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(raw)
    }

    fn cleanup_tmp_sync(&self) -> Result<(), NodError> {
        cleanup_files_recursive(&self.tmp_dir)?;
        cleanup_files_recursive(&self.staging_dir)?;
        Ok(())
    }

    fn ingest_nar_sync(
        &self,
        request: &CacheNarIngestRequest,
    ) -> Result<CacheIngestResult, NodError> {
        request.limits.validate()?;
        request.chunking.validate()?;
        if request.chunking.max as u64 > request.limits.max_chunk_bytes {
            return Err(NodError::config(
                "chunking max exceeds cache max_chunk_bytes",
            ));
        }
        if !request.source_path.is_file() {
            return Err(NodError::artifact(
                "cache.io",
                format!(
                    "source file {} does not exist",
                    request.source_path.display()
                ),
            ));
        }
        let (source_hash, source_size) = sha256_file(&request.source_path)?;
        if source_size
            > request
                .limits
                .max_nar_bytes
                .saturating_add(16 * 1024 * 1024)
        {
            return Err(ArtifactError::LimitExceeded(format!(
                "source file {source_size} bytes exceeds cache limit"
            ))
            .into());
        }
        if let Some(expected) = request.source_file_hash {
            if expected != source_hash {
                return Err(ArtifactError::HashMismatch {
                    expected: expected.to_narinfo(),
                    actual: source_hash.to_narinfo(),
                }
                .into());
            }
        }
        if let Some(expected) = request.source_file_size {
            if expected != source_size {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{expected} bytes"),
                    actual: format!("{source_size} bytes"),
                }
                .into());
            }
        }
        let mut created: Vec<ChunkEncoding> = Vec::new();
        let result = (|| -> Result<CacheIngestResult, NodError> {
            let (raw_path, raw_hash, raw_size, is_temp) = match request.source_compression {
                CacheCompression::None => {
                    if source_size > request.limits.max_nar_bytes {
                        return Err(ArtifactError::LimitExceeded(format!(
                            "NAR size {source_size} exceeds {}",
                            request.limits.max_nar_bytes
                        ))
                        .into());
                    }
                    (request.source_path.clone(), source_hash, source_size, false)
                }
                CacheCompression::Zstd => {
                    let temp = self
                        .tmp_dir
                        .join(format!("raw-ingest-{}.nar", Uuid::new_v4()));
                    let _ = ensure_shared_dir(&self.tmp_dir);
                    let decompressed = decompress_file_to_path(
                        CacheCompression::Zstd,
                        &request.source_path,
                        &temp,
                        request.limits.max_nar_bytes,
                    )?;
                    let (hash, size) = sha256_file(&temp)?;
                    if size != decompressed {
                        let _ = fs::remove_file(&temp);
                        return Err(NodError::artifact(
                            "cache.io",
                            "decompressed NAR size mismatch",
                        ));
                    }
                    (temp, hash, size, true)
                }
            };
            let outcome = (|| -> Result<CacheIngestResult, NodError> {
                if raw_size == 0 {
                    return Err(NodError::artifact("cache.invalid_nar", "raw NAR is empty"));
                }
                if raw_size > request.limits.max_nar_bytes {
                    return Err(ArtifactError::LimitExceeded(format!(
                        "NAR size {raw_size} exceeds {}",
                        request.limits.max_nar_bytes
                    ))
                    .into());
                }
                if let Some(expected) = request.expected_nar_hash {
                    if expected != raw_hash {
                        return Err(ArtifactError::HashMismatch {
                            expected: expected.to_narinfo(),
                            actual: raw_hash.to_narinfo(),
                        }
                        .into());
                    }
                }
                if let Some(expected) = request.expected_nar_size {
                    if expected != raw_size {
                        return Err(ArtifactError::HashMismatch {
                            expected: format!("{expected} bytes"),
                            actual: format!("{raw_size} bytes"),
                        }
                        .into());
                    }
                }
                validate_nar_file(&raw_path)?;
                let level = validate_level(request.store_compression, request.store_level)?;
                let file = File::open(&raw_path).map_err(|error| {
                    storage_error(&format!("cannot open NAR {}", raw_path.display()), error)
                })?;
                let mut reader =
                    FastCdcReader::new(std::io::BufReader::new(file), request.chunking);
                let mut chunks = Vec::new();
                let mut records: BTreeMap<ArtifactHash, ChunkRecord> = BTreeMap::new();
                let mut new_encodings = Vec::new();
                let mut offset = 0u64;
                let mut chunks_written = 0u64;
                let mut chunks_deduplicated = 0u64;
                let mut bytes_stored = 0u64;
                let mut bytes_deduplicated = 0u64;
                while let Some(raw) = reader
                    .next_chunk()
                    .map_err(|error| storage_error("cannot read raw NAR", error))?
                {
                    if chunks.len() >= request.limits.max_chunks {
                        return Err(ArtifactError::LimitExceeded(format!(
                            "NAR chunk count exceeds {}",
                            request.limits.max_chunks
                        ))
                        .into());
                    }
                    let raw_len = raw.len() as u64;
                    if raw_len > request.limits.max_chunk_bytes {
                        return Err(ArtifactError::LimitExceeded(format!(
                            "chunk {raw_len} bytes exceeds {}",
                            request.limits.max_chunk_bytes
                        ))
                        .into());
                    }
                    let content_hash = ArtifactHash::of_bytes(&raw);
                    let encoded = compress_bytes(request.store_compression, level, &raw)?;
                    let encoded_hash = ArtifactHash::of_bytes(&encoded);
                    let encoding = ChunkEncoding {
                        codec: request.store_compression,
                        level,
                        encoded_hash,
                        raw_len,
                        encoded_len: encoded.len() as u64,
                    };
                    let is_new = self.put_encoded_chunk_sync(
                        &request.namespace,
                        request.pool,
                        &encoding,
                        &encoded,
                    )?;
                    if is_new {
                        chunks_written += 1;
                        bytes_stored = bytes_stored.saturating_add(encoding.encoded_len);
                        created.push(encoding.clone());
                        new_encodings.push(encoded_hash);
                    } else {
                        chunks_deduplicated += 1;
                        bytes_deduplicated =
                            bytes_deduplicated.saturating_add(encoding.encoded_len);
                    }
                    chunks.push(NarChunk {
                        content_hash,
                        offset,
                        raw_len,
                    });
                    offset = offset.saturating_add(raw_len);
                    let record = records.entry(content_hash).or_insert_with(|| ChunkRecord {
                        content_hash,
                        raw_len,
                        encodings: Vec::new(),
                    });
                    if !record
                        .encodings
                        .iter()
                        .any(|item| item.encoded_hash == encoded_hash)
                    {
                        if record.encodings.len() >= 4 {
                            return Err(ArtifactError::LimitExceeded(
                                "chunk encoding variants exceed 4".into(),
                            )
                            .into());
                        }
                        record.encodings.push(encoding);
                    }
                }
                if offset != raw_size {
                    return Err(NodError::artifact(
                        "cache.io",
                        "chunked NAR size does not match raw size",
                    ));
                }
                let chunks_total = chunks.len() as u64;
                Ok(CacheIngestResult {
                    transaction_id: request.transaction_id,
                    nar_hash: raw_hash,
                    nar_size: raw_size,
                    chunks,
                    chunk_records: records.into_values().collect(),
                    manifest_bytes: 0,
                    chunks_total,
                    chunks_written,
                    chunks_deduplicated,
                    bytes_stored,
                    bytes_deduplicated,
                    new_encodings,
                    full_nar_verified: true,
                })
            })();
            if is_temp {
                let _ = fs::remove_file(&raw_path);
            }
            outcome
        })();
        if result.is_err() {
            for encoding in &created {
                let path = self.chunk_path(&request.namespace, request.pool, encoding);
                let _ = fs::remove_file(path);
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_variant_sync(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        manifest: &CacheManifest,
        chunk_records: &[ChunkRecord],
        compression: CacheCompression,
        level: Option<i32>,
        limits: &CacheLimits,
    ) -> Result<NarVariant, NodError> {
        manifest.validate(limits)?;
        let level = validate_level(compression, level)?;
        let by_hash: BTreeMap<ArtifactHash, &ChunkRecord> = chunk_records
            .iter()
            .map(|record| (record.content_hash, record))
            .collect();
        let dir = self.variant_dir(namespace, &manifest.nar_hash);
        ensure_shared_dir(&dir)
            .map_err(|error| storage_error("cannot create variant dir", error))?;
        let (path, sidecar) = self.variant_paths(
            namespace,
            &NarVariant {
                nar_hash: manifest.nar_hash,
                compression,
                level,
                file_hash: manifest.nar_hash,
                file_size: manifest.nar_size,
                chunks: Vec::new(),
                url: "nar/placeholder".into(),
                created_at: manifest.created_at,
            },
        );
        let temp = self.tmp_dir.join(format!("variant-{}.tmp", Uuid::new_v4()));
        let result = (|| -> Result<NarVariant, NodError> {
            let mut file = File::create(&temp)
                .map_err(|error| storage_error("cannot create variant temp", error))?;
            let mut hasher = Sha256::new();
            let mut segments = Vec::with_capacity(manifest.chunks.len());
            let mut encoded_offset = 0u64;
            let mut raw_offset = 0u64;
            for chunk in &manifest.chunks {
                let record = by_hash.get(&chunk.content_hash).ok_or_else(|| {
                    NodError::artifact(
                        "cache.missing_chunk",
                        format!("chunk {} missing for variant", chunk.content_hash),
                    )
                })?;
                if record.raw_len != chunk.raw_len {
                    return Err(ArtifactError::HashMismatch {
                        expected: format!("{} raw bytes", chunk.raw_len),
                        actual: format!("{} raw bytes", record.raw_len),
                    }
                    .into());
                }
                let raw = self.read_chunk_raw_sync(namespace, pool, record)?;
                let bytes = match compression {
                    CacheCompression::None => raw,
                    CacheCompression::Zstd => compress_bytes(
                        CacheCompression::Zstd,
                        Some(level.unwrap_or(DEFAULT_ZSTD_LEVEL)),
                        &raw,
                    )?,
                };
                file.write_all(&bytes)
                    .map_err(|error| storage_error("cannot write variant", error))?;
                hasher.update(&bytes);
                let encoded_len = bytes.len() as u64;
                segments.push(NarVariantChunk {
                    raw_offset,
                    raw_len: chunk.raw_len,
                    encoded_offset,
                    encoded_len,
                });
                encoded_offset = encoded_offset.saturating_add(encoded_len);
                raw_offset = raw_offset.saturating_add(chunk.raw_len);
            }
            file.flush()
                .map_err(|error| storage_error("cannot flush variant", error))?;
            file.sync_all()
                .map_err(|error| storage_error("cannot fsync variant", error))?;
            drop(file);
            if raw_offset != manifest.nar_size {
                return Err(NodError::artifact("cache.io", "variant raw size mismatch"));
            }
            set_shared_permissions(&temp)?;
            fs::rename(&temp, &path)
                .map_err(|error| storage_error("cannot install variant file", error))?;
            let digest = hasher.finalize();
            let mut hash_bytes = [0u8; 32];
            hash_bytes.copy_from_slice(&digest);
            let file_hash = NixSha256::from_bytes(hash_bytes);
            let url = format!(
                "nar/{}{}",
                nix_base32_encode(file_hash.as_bytes()),
                compression.extension()
            );
            let variant = NarVariant {
                nar_hash: manifest.nar_hash,
                compression,
                level,
                file_hash,
                file_size: encoded_offset,
                chunks: segments,
                url,
                created_at: nod_domain::time::now(),
            };
            variant.validate(manifest)?;
            let sidecar_bytes = serde_json::to_vec_pretty(&variant)
                .map_err(|error| storage_error("cannot serialize variant metadata", error))?;
            write_atomic_shared_bytes(&sidecar, &sidecar_bytes)?;
            Ok(variant)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    async fn load_existing_variant(
        &self,
        namespace: &CacheNamespace,
        manifest: &CacheManifest,
        compression: CacheCompression,
        level: Option<i32>,
    ) -> Result<Option<NarVariant>, NodError> {
        let placeholder = NarVariant {
            nar_hash: manifest.nar_hash,
            compression,
            level,
            file_hash: manifest.nar_hash,
            file_size: manifest.nar_size,
            chunks: Vec::new(),
            url: "nar/placeholder".into(),
            created_at: manifest.created_at,
        };
        let (path, sidecar) = self.variant_paths(namespace, &placeholder);
        if !path.is_file() || !sidecar.is_file() {
            return Ok(None);
        }
        let raw = match fs::read(&sidecar) {
            Ok(raw) => raw,
            Err(_) => return Ok(None),
        };
        let variant: NarVariant = match serde_json::from_slice(&raw) {
            Ok(variant) => variant,
            Err(_) => return Ok(None),
        };
        if variant.validate(manifest).is_err() {
            return Ok(None);
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return Ok(None),
        };
        if metadata.len() != variant.file_size {
            return Ok(None);
        }
        let (file_hash, file_size) = sha256_file(&path)?;
        if file_hash != variant.file_hash || file_size != variant.file_size {
            return Ok(None);
        }
        Ok(Some(variant))
    }

    async fn variant_lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.variant_locks.lock().await;
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn scan_chunk_scope(
        &self,
        scope: &Path,
        limits: &CacheLimits,
    ) -> Result<Vec<ChunkRecord>, NodError> {
        if !scope.exists() {
            return Ok(Vec::new());
        }
        let mut records: BTreeMap<ArtifactHash, ChunkRecord> = BTreeMap::new();
        let mut stack = vec![scope.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if metadata.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some((hash_part, tag)) = name.split_once('.') else {
                    continue;
                };
                let Ok(encoded_hash) = ArtifactHash::parse_hex(hash_part) else {
                    continue;
                };
                let Some((codec, level)) = parse_codec_tag(tag) else {
                    continue;
                };
                let bytes = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(_) => continue,
                };
                if bytes.len() as u64 > limits.max_nar_bytes {
                    continue;
                }
                if ArtifactHash::of_bytes(&bytes) != encoded_hash {
                    continue;
                }
                let raw =
                    match decompress_bytes(codec, &bytes, limits.max_chunk_bytes.saturating_add(1))
                    {
                        Ok(raw) => raw,
                        Err(_) => continue,
                    };
                let raw_len = raw.len() as u64;
                if raw_len == 0 || raw_len > limits.max_chunk_bytes {
                    continue;
                }
                let content_hash = ArtifactHash::of_bytes(&raw);
                let encoding = ChunkEncoding {
                    codec,
                    level,
                    encoded_hash,
                    raw_len,
                    encoded_len: bytes.len() as u64,
                };
                let record = records.entry(content_hash).or_insert_with(|| ChunkRecord {
                    content_hash,
                    raw_len,
                    encodings: Vec::new(),
                });
                if record.raw_len == raw_len
                    && !record
                        .encodings
                        .iter()
                        .any(|item| item.encoded_hash == encoded_hash)
                {
                    record.encodings.push(encoding);
                }
            }
        }
        Ok(records.into_values().collect())
    }
}

#[async_trait]
impl CacheStoragePort for LocalCacheStorage {
    async fn put_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        data: &[u8],
    ) -> Result<bool, NodError> {
        self.put_encoded_chunk_sync(namespace, pool, encoding, data)
    }

    async fn get_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        self.get_encoded_chunk_sync(namespace, pool, encoding, max_bytes)
    }

    async fn has_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> Result<bool, NodError> {
        Ok(self.chunk_path(namespace, pool, encoding).is_file())
    }

    async fn remove_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> Result<bool, NodError> {
        let path = self.chunk_path(namespace, pool, encoding);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(storage_error("cannot remove chunk object", error)),
        }
    }

    async fn put_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        bytes: &[u8],
    ) -> Result<(), NodError> {
        if ArtifactHash::of_bytes(bytes) != *manifest_hash {
            return Err(ArtifactError::HashMismatch {
                expected: manifest_hash.to_hex(),
                actual: ArtifactHash::of_bytes(bytes).to_hex(),
            }
            .into());
        }
        write_atomic_shared_bytes(&self.manifest_path(namespace, manifest_hash), bytes)
    }

    async fn get_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        let path = self.manifest_path(namespace, manifest_hash);
        let bytes = fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                NodError::artifact("cache.not_found", "manifest object is missing")
            } else {
                storage_error("cannot read manifest object", error)
            }
        })?;
        if bytes.len() as u64 > max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "manifest object {} exceeds {max_bytes} bytes",
                bytes.len()
            ))
            .into());
        }
        if ArtifactHash::of_bytes(&bytes) != *manifest_hash {
            return Err(ArtifactError::HashMismatch {
                expected: manifest_hash.to_hex(),
                actual: ArtifactHash::of_bytes(&bytes).to_hex(),
            }
            .into());
        }
        Ok(bytes)
    }

    async fn remove_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<bool, NodError> {
        match fs::remove_file(self.manifest_path(namespace, manifest_hash)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(storage_error("cannot remove manifest object", error)),
        }
    }

    async fn list_manifest_objects(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<ArtifactHash>, NodError> {
        let scope = self.root.join("manifests").join(Self::ns_scope(namespace));
        if !scope.exists() {
            return Ok(Vec::new());
        }
        let mut hashes = BTreeSet::new();
        let mut stack = vec![scope];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if metadata.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(hash_part) = name.strip_suffix(".json") else {
                    continue;
                };
                if let Ok(hash) = ArtifactHash::parse_hex(hash_part) {
                    hashes.insert(hash);
                }
            }
        }
        Ok(hashes.into_iter().collect())
    }

    async fn scan_chunks(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        limits: &CacheLimits,
    ) -> Result<Vec<ChunkRecord>, NodError> {
        let scope = self
            .root
            .join("chunks")
            .join(Self::scope_key(pool, namespace));
        self.scan_chunk_scope(&scope, limits)
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(self.root.as_os_str().as_bytes())
            .map_err(|_| NodError::artifact("cache.io", "cache root contains NUL"))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if result != 0 {
            return Err(storage_error(
                "cannot stat cache filesystem",
                std::io::Error::last_os_error(),
            ));
        }
        Ok((stat.f_frsize as u64).saturating_mul(stat.f_bavail as u64))
    }

    async fn read_temp_range(
        &self,
        path: &Path,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, NodError> {
        if !path.starts_with(&self.tmp_dir) {
            return Err(ArtifactError::PathTraversal(format!(
                "refusing to read non-temp path {}",
                path.display()
            ))
            .into());
        }
        read_file_range(path, offset, len)
    }

    async fn write_temp_range(
        &self,
        path: &Path,
        offset: u64,
        data: &[u8],
    ) -> Result<(), NodError> {
        if !path.starts_with(&self.tmp_dir) {
            return Err(ArtifactError::PathTraversal(format!(
                "refusing to write non-temp path {}",
                path.display()
            ))
            .into());
        }
        use std::io::{Seek, SeekFrom, Write};
        let mut file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| storage_error("cannot open temporary file", error))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| storage_error("cannot seek temporary file", error))?;
        file.write_all(data)
            .map_err(|error| storage_error("cannot write temporary file", error))?;
        file.flush()
            .map_err(|error| storage_error("cannot flush temporary file", error))?;
        Ok(())
    }

    async fn cleanup_tmp(&self) -> Result<(), NodError> {
        self.cleanup_tmp_sync()
    }

    async fn create_temp_file(&self, prefix: &str) -> Result<PathBuf, NodError> {
        if prefix.is_empty()
            || prefix.len() > 64
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(NodError::artifact(
                "cache.io",
                "invalid temporary file prefix",
            ));
        }
        ensure_shared_dir(&self.tmp_dir)
            .map_err(|error| storage_error("cannot create temp dir", error))?;
        let path = self
            .tmp_dir
            .join(format!("{prefix}-{}.tmp", Uuid::new_v4()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode_private()
            .open(&path)
            .map_err(|error| storage_error("cannot create temporary file", error))?;
        set_shared_permissions(&path)?;
        Ok(path)
    }

    async fn remove_temp_file(&self, path: &Path) -> Result<(), NodError> {
        if !path.starts_with(&self.tmp_dir) {
            return Err(ArtifactError::PathTraversal(format!(
                "refusing to remove non-temp path {}",
                path.display()
            ))
            .into());
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage_error("cannot remove temporary file", error)),
        }
    }
}

#[async_trait]
impl CacheDataPort for LocalCacheStorage {
    async fn ingest_nar(
        &self,
        request: CacheNarIngestRequest,
    ) -> Result<CacheIngestResult, NodError> {
        self.ingest_nar_sync(&request)
    }

    async fn ensure_variant(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        manifest: &CacheManifest,
        chunk_records: &[ChunkRecord],
        compression: CacheCompression,
        level: Option<i32>,
        limits: &CacheLimits,
    ) -> Result<NarVariant, NodError> {
        let level = validate_level(compression, level)?;
        if let Some(existing) = self
            .load_existing_variant(namespace, manifest, compression, level)
            .await?
        {
            return Ok(existing);
        }
        let key = format!(
            "{}\0{}\0{}\0{}",
            namespace,
            manifest.nar_hash.to_narinfo(),
            compression.as_str(),
            level
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        );
        let lock = self.variant_lock(&key).await;
        let _guard = lock.lock().await;
        if let Some(existing) = self
            .load_existing_variant(namespace, manifest, compression, level)
            .await?
        {
            return Ok(existing);
        }
        self.generate_variant_sync(
            namespace,
            pool,
            manifest,
            chunk_records,
            compression,
            level,
            limits,
        )
    }

    async fn remove_variant(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> Result<bool, NodError> {
        let (path, sidecar) = self.variant_paths(namespace, variant);
        let removed = match fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(storage_error("cannot remove variant file", error)),
        };
        let _ = fs::remove_file(&sidecar);
        Ok(removed)
    }

    async fn scan_nar_file(
        &self,
        path: &Path,
        chunking: ChunkingSpec,
        limits: &CacheLimits,
        expected_nar_hash: Option<NixSha256>,
        expected_nar_size: Option<u64>,
    ) -> Result<CacheNarScan, NodError> {
        chunking.validate()?;
        limits.validate()?;
        validate_nar_file(path)?;
        let (nar_hash, nar_size) = sha256_file(path)?;
        if let Some(expected) = expected_nar_hash {
            if expected != nar_hash {
                return Err(ArtifactError::HashMismatch {
                    expected: expected.to_narinfo(),
                    actual: nar_hash.to_narinfo(),
                }
                .into());
            }
        }
        if let Some(expected) = expected_nar_size {
            if expected != nar_size {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{expected} bytes"),
                    actual: format!("{nar_size} bytes"),
                }
                .into());
            }
        }
        let file = File::open(path)
            .map_err(|error| storage_error("cannot open NAR for chunk scan", error))?;
        let mut reader = FastCdcReader::new(file, chunking);
        let mut chunks = Vec::new();
        let mut offset = 0u64;
        loop {
            let chunk = reader
                .next_chunk()
                .map_err(|error| storage_error("cannot read NAR for chunk scan", error))?;
            let Some(chunk) = chunk else { break };
            if chunk.is_empty() {
                continue;
            }
            if chunk.len() as u64 > limits.max_chunk_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "scanned chunk length {} exceeds {}",
                    chunk.len(),
                    limits.max_chunk_bytes
                ))
                .into());
            }
            if chunks.len() >= limits.max_chunks {
                return Err(ArtifactError::LimitExceeded(format!(
                    "scanned chunk count exceeds {}",
                    limits.max_chunks
                ))
                .into());
            }
            let content_hash = ArtifactHash::of_bytes(&chunk);
            chunks.push(NarChunk {
                content_hash,
                offset,
                raw_len: chunk.len() as u64,
            });
            offset = offset.saturating_add(chunk.len() as u64);
            if offset > limits.max_nar_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "scanned NAR exceeds {} bytes",
                    limits.max_nar_bytes
                ))
                .into());
            }
        }
        if offset != nar_size {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{nar_size} scanned bytes"),
                actual: format!("{offset} bytes"),
            }
            .into());
        }
        if chunks.is_empty() {
            return Err(ArtifactError::InvalidInput("NAR scan produced no chunks".into()).into());
        }
        Ok(CacheNarScan {
            nar_hash,
            nar_size,
            chunks,
        })
    }

    async fn read_chunk_raw(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        record: &ChunkRecord,
    ) -> Result<Vec<u8>, NodError> {
        record.validate()?;
        let encoding = record
            .encodings
            .iter()
            .find(|encoding| encoding.codec == CacheCompression::None)
            .or_else(|| record.encodings.first())
            .ok_or_else(|| NodError::artifact("cache.io", "chunk record has no stored encoding"))?;
        let encoded = self
            .get_encoded_chunk(namespace, pool, encoding, encoding.encoded_len)
            .await?;
        let raw = decompress_bytes(encoding.codec, &encoded, record.raw_len.saturating_add(1))?;
        if raw.len() as u64 != record.raw_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} raw bytes", record.raw_len),
                actual: format!("{} raw bytes", raw.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&raw);
        if actual != record.content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: record.content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(raw)
    }

    async fn verify_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        record: &ChunkRecord,
        encoding: &ChunkEncoding,
    ) -> Result<(), NodError> {
        encoding.validate(record.raw_len)?;
        let encoded =
            self.get_encoded_chunk_sync(namespace, pool, encoding, encoding.encoded_len)?;
        let raw = decompress_bytes(encoding.codec, &encoded, record.raw_len.saturating_add(1))?;
        if raw.len() as u64 != record.raw_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} raw bytes", record.raw_len),
                actual: format!("{} raw bytes", raw.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&raw);
        if actual != record.content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: record.content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(())
    }

    async fn verify_manifest(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        manifest: &CacheManifest,
        records: &[ChunkRecord],
    ) -> Vec<CacheVerifyIssue> {
        let by_hash: BTreeMap<ArtifactHash, &ChunkRecord> = records
            .iter()
            .map(|record| (record.content_hash, record))
            .collect();
        let mut issues = Vec::new();
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        for chunk in &manifest.chunks {
            let Some(record) = by_hash.get(&chunk.content_hash) else {
                issues.push(CacheVerifyIssue {
                    store_path: Some(manifest.store_path.clone()),
                    chunk_hash: Some(chunk.content_hash),
                    kind: "missing_chunk".into(),
                    detail: "chunk record missing during NAR reconstruction".into(),
                });
                continue;
            };
            if record.raw_len != chunk.raw_len {
                issues.push(CacheVerifyIssue {
                    store_path: Some(manifest.store_path.clone()),
                    chunk_hash: Some(chunk.content_hash),
                    kind: "hash_mismatch".into(),
                    detail: format!(
                        "chunk raw_len {} does not match manifest {}",
                        record.raw_len, chunk.raw_len
                    ),
                });
                continue;
            }
            match self.read_chunk_raw_sync(namespace, pool, record) {
                Ok(raw) => {
                    hasher.update(&raw);
                    total = total.saturating_add(raw.len() as u64);
                }
                Err(error) => {
                    issues.push(CacheVerifyIssue {
                        store_path: Some(manifest.store_path.clone()),
                        chunk_hash: Some(chunk.content_hash),
                        kind: "chunk_verify".into(),
                        detail: error.to_string(),
                    });
                }
            }
        }
        if issues.is_empty() {
            let digest = hasher.finalize();
            let mut bytes = [0u8; 32];
            bytes.copy_from_slice(&digest);
            let actual = NixSha256::from_bytes(bytes);
            if actual != manifest.nar_hash || total != manifest.nar_size {
                issues.push(CacheVerifyIssue {
                    store_path: Some(manifest.store_path.clone()),
                    chunk_hash: None,
                    kind: "corrupt_nar".into(),
                    detail: format!(
                        "reconstructed NAR hash/size {} / {} does not match manifest {} / {}",
                        actual, total, manifest.nar_hash, manifest.nar_size
                    ),
                });
            }
        }
        issues
    }

    async fn verify_variant(&self, namespace: &CacheNamespace, variant: &NarVariant) -> bool {
        let path = self.variant_file_path(namespace, variant);
        let Ok(metadata) = fs::metadata(&path) else {
            return false;
        };
        if metadata.len() != variant.file_size {
            return false;
        }
        match sha256_file(&path) {
            Ok((hash, size)) => hash == variant.file_hash && size == variant.file_size,
            Err(_) => false,
        }
    }

    async fn export_objects(
        &self,
        request: CacheBackupExport,
    ) -> Result<CacheBackupExportOutcome, NodError> {
        fs::create_dir_all(&request.destination).map_err(|error| {
            storage_error(
                &format!(
                    "cannot create export destination {}",
                    request.destination.display()
                ),
                error,
            )
        })?;
        let manifest_dir = request.destination.join("manifests");
        let chunk_dir = request.destination.join("chunks");
        let variant_dir = request.destination.join("variants");
        for dir in [&manifest_dir, &chunk_dir, &variant_dir] {
            fs::create_dir_all(dir)
                .map_err(|error| storage_error("cannot create export directory", error))?;
        }
        let document_path = request.destination.join("export.json");
        write_atomic_shared_bytes(&document_path, &request.document)?;
        let mut bytes = request.document.len() as u64;
        let mut manifests = 0u64;
        for hash in &request.manifest_hashes {
            let source = self.manifest_path(&request.namespace, hash);
            let target = manifest_dir.join(format!("{}.json", hash.to_hex()));
            let size = fs::copy(&source, &target).map_err(|error| {
                storage_error(&format!("cannot copy manifest {hash} into export"), error)
            })?;
            bytes = bytes.saturating_add(size);
            manifests += 1;
        }
        let mut chunks = 0u64;
        for encoding in &request.chunk_encodings {
            let source = self.chunk_path(&request.namespace, request.chunk_pool, encoding);
            let target = chunk_dir.join(format!(
                "{}.{}",
                encoding.encoded_hash.to_hex(),
                encoding.codec_tag()
            ));
            let size = fs::copy(&source, &target).map_err(|error| {
                storage_error(
                    &format!("cannot copy chunk {} into export", encoding.encoded_hash),
                    error,
                )
            })?;
            bytes = bytes.saturating_add(size);
            chunks += 1;
        }
        let mut variants = 0u64;
        for variant in &request.variants {
            let source = self.variant_file_path(&request.namespace, variant);
            let target = variant_dir.join(format!(
                "{}-{}-{}.variant",
                variant.nar_hash.to_narinfo().replace(':', "_"),
                variant.compression.as_str(),
                variant
                    .level
                    .map(|level| level.to_string())
                    .unwrap_or_else(|| "-".into())
            ));
            let size = fs::copy(&source, &target)
                .map_err(|error| storage_error("cannot copy variant into export", error))?;
            bytes = bytes.saturating_add(size);
            variants += 1;
        }
        Ok(CacheBackupExportOutcome {
            manifests,
            chunks,
            variants,
            bytes,
        })
    }
}

/// Reads a byte range from a variant file (helper for the HTTP adapter).
pub fn read_file_range(path: &Path, start: u64, len: u64) -> Result<Vec<u8>, NodError> {
    let mut file = File::open(path)
        .map_err(|error| storage_error(&format!("cannot open {}", path.display()), error))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|error| storage_error("cannot seek variant file", error))?;
    let mut out = vec![0u8; len as usize];
    file.read_exact(&mut out)
        .map_err(|error| storage_error("cannot read variant range", error))?;
    Ok(out)
}
