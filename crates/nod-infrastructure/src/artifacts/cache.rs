//! Local content-addressed artifact cache under node shared state.
//!
//! Blobs are stored in an `iroh-blobs` filesystem store (BLAKE3 verified,
//! deduplicated, partial downloads resumable), manifests are indexed by
//! artifact id, temporary payload files live under `<cache>/tmp`, and the
//! serving allowlist is persisted under `<cache>/allowlist.json`.

use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use ::iroh_blobs::api::blobs::AddBytesOptions;
use ::iroh_blobs::store::fs::FsStore;
use ::iroh_blobs::{BlobFormat, Hash as IrohHash};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use nod_domain::artifact::{
    validate_artifact_id, ArtifactChunk, ArtifactChunking, ArtifactError, ArtifactHash,
    ArtifactManifest, ArtifactProgress, ArtifactProgressCallback,
};
use nod_domain::errors::NodError;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactWorkspacePort};

use crate::state::shared::write_atomic_shared;

/// Local content-addressed cache and workspace.
#[derive(Debug)]
pub struct LocalArtifactCache {
    root: PathBuf,
    store: FsStore,
    allowlist: RwLock<BTreeSet<ArtifactHash>>,
    free_space_override: Option<u64>,
}

impl LocalArtifactCache {
    /// Opens or creates the cache at `root`.
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self, NodError> {
        let root = root.into();
        for dir in [
            root.clone(),
            root.join("blobs"),
            root.join("tmp"),
            root.join("artifacts"),
        ] {
            tokio::fs::create_dir_all(&dir).await.map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!(
                        "cannot create artifact cache directory {}: {error}",
                        dir.display()
                    ),
                )
            })?;
        }
        let store = FsStore::load(root.join("blobs")).await.map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("cannot open blob store in {}: {error}", root.display()),
            )
        })?;
        let allowlist = load_allowlist(&root.join("allowlist.json"))?;
        Ok(Self {
            root,
            store,
            allowlist: RwLock::new(allowlist),
            free_space_override: None,
        })
    }

    /// Overrides reported free space (test hook for disk-full preflight).
    pub fn with_free_space_override(mut self, bytes: u64) -> Self {
        self.free_space_override = Some(bytes);
        self
    }

    /// Cache root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Underlying iroh-blobs filesystem store.
    pub fn fs_store(&self) -> &FsStore {
        &self.store
    }

    /// Whether `hash` is explicitly allowed to be served.
    pub fn is_servable(&self, hash: &ArtifactHash) -> bool {
        self.allowlist
            .read()
            .map(|set| set.contains(hash))
            .unwrap_or(false)
    }

    /// Persists the allowlist atomically.
    fn persist_allowlist(&self) -> Result<(), NodError> {
        let hashes = self
            .allowlist
            .read()
            .map(|set| set.iter().map(|hash| hash.to_hex()).collect::<Vec<_>>())
            .map_err(|_| NodError::artifact("artifact.io", "allowlist lock poisoned"))?;
        let bytes = serde_json::to_vec_pretty(&hashes)
            .map_err(|error| NodError::artifact("artifact.io", error.to_string()))?;
        write_atomic_shared(&self.root.join("allowlist.json"), &bytes).map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("cannot persist artifact allowlist: {error}"),
            )
        })
    }

    /// Shuts down the underlying blob store cleanly.
    pub async fn shutdown(&self) {
        let _ = self.store.shutdown().await;
    }
}

fn load_allowlist(path: &Path) -> Result<BTreeSet<ArtifactHash>, NodError> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => {
            return Err(NodError::artifact(
                "artifact.io",
                format!("cannot read artifact allowlist {}: {error}", path.display()),
            ))
        }
    };
    let values: Vec<String> = serde_json::from_slice(&raw).map_err(|error| {
        NodError::artifact(
            "artifact.io",
            format!("invalid artifact allowlist {}: {error}", path.display()),
        )
    })?;
    let mut set = BTreeSet::new();
    for value in values {
        set.insert(ArtifactHash::parse_hex(&value)?);
    }
    Ok(set)
}

fn iroh_hash(hash: &ArtifactHash) -> IrohHash {
    IrohHash::from_bytes(*hash.as_bytes())
}

fn artifact_hash(hash: &IrohHash) -> ArtifactHash {
    ArtifactHash::from_bytes(*hash.as_bytes())
}

fn store_error(context: &str, error: impl std::fmt::Display) -> NodError {
    NodError::artifact("artifact.io", format!("{context}: {error}"))
}

#[async_trait]
impl ArtifactCachePort for LocalArtifactCache {
    async fn put_bytes(&self, hash: &ArtifactHash, data: &[u8]) -> Result<(), NodError> {
        let actual = ArtifactHash::of_bytes(data);
        if &actual != hash {
            return Err(ArtifactError::HashMismatch {
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        let tag = format!("nod:{}", hash.to_hex());
        let result = self
            .store
            .blobs()
            .add_bytes_with_opts(AddBytesOptions {
                data: Bytes::copy_from_slice(data),
                format: BlobFormat::Raw,
            })
            .with_named_tag(tag)
            .await
            .map_err(|error| store_error("cannot store artifact blob", error))?;
        if artifact_hash(&result.hash) != *hash {
            return Err(ArtifactError::HashMismatch {
                expected: hash.to_hex(),
                actual: result.hash.to_hex(),
            }
            .into());
        }
        Ok(())
    }

    async fn get_bytes(&self, hash: &ArtifactHash, max_bytes: u64) -> Result<Vec<u8>, NodError> {
        let bytes = self
            .store
            .blobs()
            .get_bytes(iroh_hash(hash))
            .await
            .map_err(|error| store_error("cannot read artifact blob", error))?;
        if bytes.len() as u64 > max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "artifact blob {hash} exceeds {max_bytes} bytes"
            ))
            .into());
        }
        let actual = ArtifactHash::of_bytes(&bytes);
        if &actual != hash {
            return Err(ArtifactError::HashMismatch {
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(bytes.to_vec())
    }

    async fn has(&self, hash: &ArtifactHash) -> Result<bool, NodError> {
        self.store
            .blobs()
            .has(iroh_hash(hash))
            .await
            .map_err(|error| store_error("cannot query artifact blob", error))
    }

    async fn remove(&self, hash: &ArtifactHash) -> Result<(), NodError> {
        let tag = format!("nod:{}", hash.to_hex());
        self.store
            .tags()
            .delete(tag)
            .await
            .map_err(|error| store_error("cannot remove artifact blob tag", error))?;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<ArtifactHash>, NodError> {
        let mut stream = self
            .store
            .tags()
            .list_prefix("nod:")
            .await
            .map_err(|error| store_error("cannot list artifact blobs", error))?;
        let mut out = BTreeSet::new();
        while let Some(item) = stream.next().await {
            let info = item.map_err(|error| store_error("cannot list artifact blobs", error))?;
            out.insert(artifact_hash(&info.hash));
        }
        Ok(out.into_iter().collect())
    }

    async fn allow_serving(&self, hash: &ArtifactHash) -> Result<(), NodError> {
        {
            let mut set = self
                .allowlist
                .write()
                .map_err(|_| NodError::artifact("artifact.io", "allowlist lock poisoned"))?;
            set.insert(*hash);
        }
        self.persist_allowlist()
    }
}

#[async_trait]
impl ArtifactWorkspacePort for LocalArtifactCache {
    async fn create_temp(&self, prefix: &str) -> Result<PathBuf, NodError> {
        if prefix.is_empty()
            || prefix.len() > 64
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(ArtifactError::InvalidInput(
                "invalid artifact temporary file prefix".into(),
            )
            .into());
        }
        let path = self
            .root
            .join("tmp")
            .join(format!("{prefix}-{}.tmp", uuid::Uuid::new_v4()));
        tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!("cannot create temporary file {}: {error}", path.display()),
                )
            })?;
        Ok(path)
    }

    async fn remove_temp(&self, path: &Path) -> Result<(), NodError> {
        let tmp = self.root.join("tmp");
        if !path.starts_with(&tmp) {
            return Err(ArtifactError::InvalidInput(format!(
                "refusing to remove non-temporary path {}",
                path.display()
            ))
            .into());
        }
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(NodError::artifact(
                "artifact.io",
                format!("cannot remove temporary file {}: {error}", path.display()),
            )),
        }
    }

    async fn store_file_chunked(
        &self,
        path: &Path,
        chunk_size: u64,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactChunking, NodError> {
        let chunk_size = chunk_size.clamp(1, nod_domain::artifact::MAX_ARTIFACT_CHUNK_BYTES);
        let mut file = tokio::fs::File::open(path).await.map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("cannot open artifact payload {}: {error}", path.display()),
            )
        })?;
        let mut full_hasher = blake3::Hasher::new();
        let mut chunks = Vec::new();
        let mut offset = 0u64;
        let mut index = 0u32;
        loop {
            let mut buffer = Vec::with_capacity(chunk_size as usize);
            let mut limited = (&mut file).take(chunk_size);
            limited.read_to_end(&mut buffer).await.map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!("cannot read artifact payload {}: {error}", path.display()),
                )
            })?;
            if buffer.is_empty() {
                break;
            }
            let length = buffer.len() as u64;
            full_hasher.update(&buffer);
            let hash = ArtifactHash::of_bytes(&buffer);
            self.put_bytes(&hash, &buffer).await?;
            chunks.push(ArtifactChunk {
                index,
                offset,
                length,
                hash,
            });
            offset = offset.saturating_add(length);
            emit(
                &progress,
                ArtifactProgress {
                    phase: "chunk".into(),
                    chunk_index: Some(index),
                    chunks_total: 0,
                    bytes_done: offset,
                    bytes_total: 0,
                    message: None,
                },
            );
            index = index.saturating_add(1);
        }
        let content_hash = ArtifactHash::from_bytes(*full_hasher.finalize().as_bytes());
        emit(
            &progress,
            ArtifactProgress {
                phase: "chunked".into(),
                chunk_index: None,
                chunks_total: chunks.len() as u32,
                bytes_done: offset,
                bytes_total: offset,
                message: None,
            },
        );
        Ok(ArtifactChunking {
            content_hash,
            size_bytes: offset,
            chunks,
        })
    }

    async fn assemble_file(
        &self,
        chunks: &[ArtifactChunk],
        destination: &Path,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<(u64, ArtifactHash), NodError> {
        let mut file = tokio::fs::File::create(destination)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!(
                        "cannot create artifact payload {}: {error}",
                        destination.display()
                    ),
                )
            })?;
        let mut hasher = blake3::Hasher::new();
        let mut offset = 0u64;
        for chunk in chunks {
            let bytes = self.get_bytes(&chunk.hash, chunk.length).await?;
            if bytes.len() as u64 != chunk.length {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} bytes", chunk.length),
                    actual: format!("{} bytes", bytes.len()),
                }
                .into());
            }
            let actual = ArtifactHash::of_bytes(&bytes);
            if actual != chunk.hash {
                return Err(ArtifactError::HashMismatch {
                    expected: chunk.hash.to_hex(),
                    actual: actual.to_hex(),
                }
                .into());
            }
            file.write_all(&bytes).await.map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!(
                        "cannot write artifact payload {}: {error}",
                        destination.display()
                    ),
                )
            })?;
            hasher.update(&bytes);
            offset = offset.saturating_add(bytes.len() as u64);
            emit(
                &progress,
                ArtifactProgress {
                    phase: "assemble".into(),
                    chunk_index: Some(chunk.index),
                    chunks_total: chunks.len() as u32,
                    bytes_done: offset,
                    bytes_total: 0,
                    message: None,
                },
            );
        }
        file.flush().await.map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!(
                    "cannot flush artifact payload {}: {error}",
                    destination.display()
                ),
            )
        })?;
        let hash = ArtifactHash::from_bytes(*hasher.finalize().as_bytes());
        Ok((offset, hash))
    }

    async fn index_manifest(
        &self,
        manifest: &ArtifactManifest,
        manifest_hash: &ArtifactHash,
    ) -> Result<(), NodError> {
        validate_artifact_id(&manifest.artifact_id)?;
        let value = serde_json::json!({
            "manifest": manifest,
            "manifest_hash": manifest_hash,
        });
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|error| NodError::artifact("artifact.io", error.to_string()))?;
        let path = self
            .root
            .join("artifacts")
            .join(format!("{}.json", manifest.artifact_id));
        write_atomic_shared(&path, &bytes).map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("cannot write artifact index {}: {error}", path.display()),
            )
        })
    }

    async fn load_manifest(
        &self,
        artifact_id: &str,
    ) -> Result<Option<(ArtifactManifest, ArtifactHash)>, NodError> {
        validate_artifact_id(artifact_id)?;
        let path = self
            .root
            .join("artifacts")
            .join(format!("{artifact_id}.json"));
        let raw = match tokio::fs::read(&path).await {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::artifact(
                    "artifact.io",
                    format!("cannot read artifact index {}: {error}", path.display()),
                ))
            }
        };
        let value: serde_json::Value = serde_json::from_slice(&raw).map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("invalid artifact index {}: {error}", path.display()),
            )
        })?;
        let manifest: ArtifactManifest = serde_json::from_value(
            value.get("manifest").cloned().unwrap_or_default(),
        )
        .map_err(|error| {
            NodError::artifact(
                "artifact.io",
                format!("invalid artifact manifest in {}: {error}", path.display()),
            )
        })?;
        let manifest_hash: ArtifactHash =
            serde_json::from_value(value.get("manifest_hash").cloned().unwrap_or_default())
                .map_err(|error| {
                    NodError::artifact(
                        "artifact.io",
                        format!("invalid artifact hash in {}: {error}", path.display()),
                    )
                })?;
        let bytes = manifest.canonical_bytes()?;
        if ArtifactHash::of_bytes(&bytes) != manifest_hash {
            return Err(ArtifactError::HashMismatch {
                expected: manifest_hash.to_hex(),
                actual: ArtifactHash::of_bytes(&bytes).to_hex(),
            }
            .into());
        }
        Ok(Some((manifest, manifest_hash)))
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        if let Some(bytes) = self.free_space_override {
            return Ok(bytes);
        }
        let path = if self.root.exists() {
            self.root.clone()
        } else {
            self.root.parent().unwrap_or(Path::new("/")).to_path_buf()
        };
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| NodError::artifact("artifact.io", "cache path contains NUL bytes"))?;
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
        Ok((stat.f_frsize as u64).saturating_mul(stat.f_bavail as u64))
    }
}

fn emit(progress: &Option<ArtifactProgressCallback>, event: ArtifactProgress) {
    if let Some(callback) = progress {
        callback(event);
    }
}
