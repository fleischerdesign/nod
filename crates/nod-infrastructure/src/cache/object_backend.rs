//! Internal object-store abstraction used by the cache storage adapter.
//!
//! The domain `CacheStoragePort`/`CacheDataPort` remain the application-facing
//! ports. This internal adapter seam lets the same chunk/manifest/variant
//! semantics run on the local filesystem or an S3-compatible object store
//! without duplicating ingest, verification or variant generation logic.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use nod_domain::artifact::ArtifactError;
use nod_domain::cache::nix::NixSha256;
use nod_domain::errors::NodError;

use crate::cache::storage::{
    ensure_shared_parent, set_shared_permissions, storage_error, write_atomic_shared_bytes,
};

/// Metadata returned by an object-store HEAD request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    /// Object size in bytes.
    pub size: u64,
    /// Backend ETag/version token, when exposed by the backend.
    pub etag: Option<String>,
}

/// Result of an idempotent immutable-object write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectPutOutcome {
    /// Whether this call created the object (`false` when identical object
    /// already existed / conditional write observed an existing key).
    pub created: bool,
    /// Backend ETag/version token, when exposed.
    pub etag: Option<String>,
}

/// Async immutable object backend for cache chunk/manifest/variant objects.
#[async_trait]
pub trait CacheObjectBackend: Send + Sync + std::fmt::Debug {
    /// Stores small object bytes keyed by a validated relative key.
    async fn put_bytes(&self, key: &str, bytes: &[u8]) -> Result<ObjectPutOutcome, NodError>;

    /// Stores a file object keyed by a validated relative key. Large objects
    /// use multipart uploads on backends that require it.
    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        size: u64,
    ) -> Result<ObjectPutOutcome, NodError>;

    /// Reads a complete object bounded by `max_bytes`, or `None` when missing.
    async fn get_bytes(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, NodError>;

    /// Reads a byte range of an existing object.
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, NodError>;

    /// Reads object metadata, or `None` when missing.
    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>, NodError>;

    /// Computes the SHA-256 and size of an object without loading it whole
    /// where the backend supports streaming, or `None` when missing.
    async fn hash_object(&self, key: &str) -> Result<Option<(NixSha256, u64)>, NodError>;

    /// Deletes an object, returning whether it existed.
    async fn delete(&self, key: &str) -> Result<bool, NodError>;

    /// Lists all object keys beginning with `prefix`, sorted.
    async fn list(&self, prefix: &str) -> Result<Vec<String>, NodError>;

    /// Local filesystem path for a key when backed by the local filesystem
    /// (used for direct local variant streaming); `None` for remote backends.
    fn local_path(&self, key: &str) -> Option<PathBuf> {
        let _ = key;
        None
    }
}

/// Validates a relative object key to prevent path traversal/unsafe names.
pub fn validate_object_key(key: &str) -> Result<(), NodError> {
    if key.is_empty() || key.len() > 1024 || key.starts_with('/') || key.ends_with('/') {
        return Err(NodError::artifact(
            "cache.storage.key",
            "object key must be a bounded relative path",
        ));
    }
    for segment in key.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(NodError::artifact(
                "cache.storage.key",
                "object key contains an invalid segment",
            ));
        }
    }
    Ok(())
}

/// Local filesystem immutable-object backend under the cache root.
#[derive(Debug, Clone)]
pub struct LocalObjectBackend {
    root: PathBuf,
}

impl LocalObjectBackend {
    /// Creates a local backend rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn object_path(&self, key: &str) -> Result<PathBuf, NodError> {
        validate_object_key(key)?;
        Ok(self.root.join(key))
    }

    fn get_bytes_sync(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, NodError> {
        let path = self.object_path(key)?;
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error("cannot stat object", error)),
        };
        if metadata.len() > max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "object {key} is {} bytes, limit is {max_bytes}",
                metadata.len()
            ))
            .into());
        }
        let bytes = fs::read(&path).map_err(|error| storage_error("cannot read object", error))?;
        if bytes.len() as u64 > max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "object {key} exceeds {max_bytes} bytes"
            ))
            .into());
        }
        Ok(Some(bytes))
    }

    fn get_range_sync(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, NodError> {
        let path = self.object_path(key)?;
        let mut file = File::open(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                NodError::artifact("cache.s3.not_found", format!("object {key} is missing"))
            } else {
                storage_error("cannot open object", error)
            }
        })?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| storage_error("cannot seek object", error))?;
        let len = usize::try_from(len)
            .map_err(|_| NodError::artifact("cache.io", "object range length exceeds usize"))?;
        let mut out = vec![0u8; len];
        file.read_exact(&mut out)
            .map_err(|error| storage_error("cannot read object range", error))?;
        Ok(out)
    }

    fn hash_sync(&self, key: &str) -> Result<Option<(NixSha256, u64)>, NodError> {
        let path = self.object_path(key)?;
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error("cannot open object", error)),
        };
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| storage_error("cannot read object", error))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            total = total.saturating_add(read as u64);
        }
        let digest = hasher.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Ok(Some((NixSha256::from_bytes(bytes), total)))
    }
}

#[async_trait]
impl CacheObjectBackend for LocalObjectBackend {
    async fn put_bytes(&self, key: &str, bytes: &[u8]) -> Result<ObjectPutOutcome, NodError> {
        let path = self.object_path(key)?;
        if path.is_file() {
            return Ok(ObjectPutOutcome {
                created: false,
                etag: None,
            });
        }
        write_atomic_shared_bytes(&path, bytes)?;
        Ok(ObjectPutOutcome {
            created: true,
            etag: None,
        })
    }

    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        size: u64,
    ) -> Result<ObjectPutOutcome, NodError> {
        let target = self.object_path(key)?;
        if target.is_file() {
            return Ok(ObjectPutOutcome {
                created: false,
                etag: None,
            });
        }
        ensure_shared_parent(&target)?;
        let temp = target.with_file_name(format!(
            ".{}.tmp-{}",
            target
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("object"),
            uuid::Uuid::new_v4()
        ));
        let result = (|| -> Result<(), NodError> {
            let mut source = File::open(path)
                .map_err(|error| storage_error("cannot open source object file", error))?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode_private()
                .open(&temp)
                .map_err(|error| storage_error("cannot create object temp", error))?;
            let copied = std::io::copy(&mut source, &mut output)
                .map_err(|error| storage_error("cannot copy object file", error))?;
            if copied != size {
                return Err(NodError::artifact(
                    "cache.io",
                    format!("object copy size {copied} does not match expected {size}"),
                ));
            }
            output
                .flush()
                .map_err(|error| storage_error("cannot flush object temp", error))?;
            output
                .sync_all()
                .map_err(|error| storage_error("cannot fsync object temp", error))?;
            set_shared_permissions(&temp)?;
            drop(output);
            fs::rename(&temp, &target)
                .map_err(|error| storage_error("cannot install object file", error))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result?;
        Ok(ObjectPutOutcome {
            created: true,
            etag: None,
        })
    }

    async fn get_bytes(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, NodError> {
        self.get_bytes_sync(key, max_bytes)
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, NodError> {
        self.get_range_sync(key, offset, len)
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>, NodError> {
        let path = self.object_path(key)?;
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => Ok(Some(ObjectMeta {
                size: metadata.len(),
                etag: None,
            })),
            Ok(_) => Err(NodError::artifact(
                "cache.storage.object",
                format!("object {key} is not a regular file"),
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage_error("cannot stat object", error)),
        }
    }

    async fn hash_object(&self, key: &str) -> Result<Option<(NixSha256, u64)>, NodError> {
        self.hash_sync(key)
    }

    async fn delete(&self, key: &str) -> Result<bool, NodError> {
        let path = self.object_path(key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(storage_error("cannot delete object", error)),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, NodError> {
        if !prefix.is_empty() {
            validate_object_key(prefix.trim_end_matches('/'))?;
        }
        let mut keys = BTreeSet::new();
        let start = prefix.trim_end_matches('/');
        let base = if start.is_empty() {
            self.root.clone()
        } else {
            self.root.join(start)
        };
        if !base.exists() {
            return Ok(Vec::new());
        }
        let mut stack = vec![base];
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
                let Ok(relative) = path.strip_prefix(&self.root) else {
                    continue;
                };
                let Some(key) = relative.to_str() else {
                    continue;
                };
                let normalized = key.replace(std::path::MAIN_SEPARATOR, "/");
                if normalized.starts_with(prefix) {
                    keys.insert(normalized);
                }
            }
        }
        Ok(keys.into_iter().collect())
    }

    fn local_path(&self, key: &str) -> Option<PathBuf> {
        validate_object_key(key).ok().map(|_| self.root.join(key))
    }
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

/// Type-erased shared object backend.
pub type SharedObjectBackend = Arc<dyn CacheObjectBackend>;
