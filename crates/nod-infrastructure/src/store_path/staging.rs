//! Shared bounded staging engine used by core store-path pulls and the cache
//! engine.
//!
//! Raw verified chunks are content-addressed and reference-counted across
//! operations/scopes. The engine enforces a hard byte/disk-percent quota
//! fail-closed, tracks reservations, persists operation records for crash
//! diagnosis, cleans temporary files and supports two startup modes:
//! ephemeral (cache Tier 1 behavior: clear everything) and persistent (core
//! behavior: verify/retain staged chunks until TTL, remove temp/ops debris).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use nod_domain::artifact::ArtifactHash;
use nod_domain::ports::store_path::{
    StorePathScratchFile, StorePathScratchPort, StorePathStagingPort,
};
use nod_domain::store_path::path::NixSha256;
use nod_domain::store_path::{
    StorePathError, StorePathLimits, StorePathManifest, StorePathStageChunkNeed,
    StorePathStageLease, StorePathStageRelease, StorePathStageStats, HARD_MAX_CHUNK_BYTES,
};
use nod_domain::time::Timestamp;

use crate::cache::storage::cleanup_files_recursive;
use crate::state::shared::{ensure_shared_dir, write_atomic_shared};

/// Clock closure used by the staging engine.
pub type StagingClock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Staging engine startup mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagingMode {
    /// Cache Tier 1 behavior: clear all previous staging state on open.
    Ephemeral,
    /// Core behavior: verify and retain staged chunks until TTL; clean temp
    /// assemblies and stale operation records.
    Persistent,
}

/// Staging error class (mapped to `store.*` codes by the core port and to
/// legacy `cache.stage.*` codes by the cache wrapper).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagingError {
    /// Concurrent transfer limit reached.
    Busy(String),
    /// Hard/percent quota or reservation exceeded.
    Quota(String),
    /// Staged chunk metadata/file mismatch or corruption.
    Corrupt(String),
    /// Operation lease is not active or expired.
    Expired(String),
    /// Invalid staging request/lease.
    Invalid(String),
    /// Staged chunk/file is missing.
    Missing(String),
    /// Configured limit exceeded.
    Limit(String),
    /// Chunk or NAR hash/size mismatch.
    HashMismatch { expected: String, actual: String },
    /// Local filesystem I/O failure.
    Io(String),
}

impl StagingError {
    /// Detail text.
    pub fn detail(&self) -> String {
        match self {
            StagingError::HashMismatch { expected, actual } => {
                format!("expected {expected}, got {actual}")
            }
            other => {
                let text = other.to_string();
                if text.len() > 512 {
                    text[..512].to_string()
                } else {
                    text
                }
            }
        }
    }
}

impl std::fmt::Display for StagingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StagingError::Busy(detail) => write!(f, "staging busy: {detail}"),
            StagingError::Quota(detail) => write!(f, "staging quota exceeded: {detail}"),
            StagingError::Corrupt(detail) => write!(f, "staged chunk corrupt: {detail}"),
            StagingError::Expired(detail) => write!(f, "staging lease expired: {detail}"),
            StagingError::Invalid(detail) => write!(f, "invalid staging input: {detail}"),
            StagingError::Missing(detail) => write!(f, "staged chunk missing: {detail}"),
            StagingError::Limit(detail) => write!(f, "staging limit exceeded: {detail}"),
            StagingError::HashMismatch { expected, actual } => {
                write!(
                    f,
                    "staging hash mismatch: expected {expected}, got {actual}"
                )
            }
            StagingError::Io(detail) => write!(f, "staging I/O error: {detail}"),
        }
    }
}

impl std::error::Error for StagingError {}

impl From<StagingError> for StorePathError {
    fn from(error: StagingError) -> Self {
        match error {
            StagingError::Busy(detail) => StorePathError::Busy(detail),
            StagingError::Quota(detail) => StorePathError::StagingQuota(detail),
            StagingError::Corrupt(detail) => {
                StorePathError::Invalid(format!("corrupt staging: {detail}"))
            }
            StagingError::Expired(detail) => {
                StorePathError::Invalid(format!("expired staging lease: {detail}"))
            }
            StagingError::Invalid(detail) => StorePathError::Invalid(detail),
            StagingError::Missing(detail) => StorePathError::NotFound(detail),
            StagingError::Limit(detail) => StorePathError::Limit(detail),
            StagingError::HashMismatch { expected, actual } => {
                StorePathError::HashMismatch { expected, actual }
            }
            StagingError::Io(detail) => StorePathError::Io(detail),
        }
    }
}

/// Staging engine configuration (generalizes cache and core staging).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingEngineConfig {
    /// Explicit byte quota (`0` = percent budget only).
    pub max_bytes: u64,
    /// Optional filesystem percentage cap (1..=90).
    pub max_disk_percent: Option<u8>,
    /// Minimum free bytes reserved by disk preflight.
    pub min_free_bytes: u64,
    /// Operation/chunk TTL in seconds.
    pub ttl_secs: u64,
    /// Temporary-file TTL in seconds.
    pub temp_ttl_secs: u64,
    /// Maximum concurrent operations.
    pub max_concurrent_transfers: u32,
    /// Periodic cleanup interval in seconds.
    pub cleanup_interval_secs: u64,
}

impl StagingEngineConfig {
    /// Builds an engine config from core store-path staging limits.
    pub fn from_store_limits(limits: &nod_domain::store_path::StoreStagingLimits) -> Self {
        Self {
            max_bytes: limits.max_bytes,
            max_disk_percent: Some(limits.max_disk_percent),
            min_free_bytes: limits.min_free_bytes,
            ttl_secs: limits.ttl_secs,
            temp_ttl_secs: limits.ttl_secs,
            max_concurrent_transfers: limits.max_concurrent_transfers,
            cleanup_interval_secs: limits.cleanup_interval_secs,
        }
    }

    /// Sets the temporary-file TTL independently from the operation/chunk TTL.
    pub fn with_temp_ttl_secs(mut self, temp_ttl_secs: u64) -> Self {
        self.temp_ttl_secs = temp_ttl_secs.max(1);
        self
    }

    /// Builds an engine config from legacy cache stage config.
    pub fn from_cache_config(config: &nod_domain::cache::config::CacheStageConfig) -> Self {
        Self {
            max_bytes: config.max_bytes,
            max_disk_percent: config.max_disk_percent,
            min_free_bytes: 0,
            ttl_secs: config.ttl_secs,
            temp_ttl_secs: config.ttl_secs,
            max_concurrent_transfers: config.max_concurrent_transfers,
            cleanup_interval_secs: config.cleanup_interval_secs,
        }
    }

    /// Validates config values.
    pub fn validate(&self) -> Result<(), StagingError> {
        if self.max_bytes == 0 && self.max_disk_percent.is_none() {
            return Err(StagingError::Invalid(
                "staging config requires max_bytes or max_disk_percent".into(),
            ));
        }
        if let Some(percent) = self.max_disk_percent {
            if percent == 0 || percent > 90 {
                return Err(StagingError::Invalid(
                    "max_disk_percent must be 1..=90".into(),
                ));
            }
        }
        if self.ttl_secs == 0 || self.temp_ttl_secs == 0 || self.cleanup_interval_secs == 0 {
            return Err(StagingError::Invalid(
                "staging/temp TTL and cleanup interval must be greater than zero".into(),
            ));
        }
        if self.max_concurrent_transfers == 0 || self.max_concurrent_transfers > 256 {
            return Err(StagingError::Invalid(
                "max_concurrent_transfers must be 1..=256".into(),
            ));
        }
        Ok(())
    }
}

/// Cleanup pass result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagingCleanupReport {
    /// Chunks removed.
    pub chunks_removed: u64,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
    /// Expired operations released.
    pub expired_operations: u64,
}

/// Full engine stats snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagingStats {
    /// Configured hard byte quota.
    pub max_bytes: u64,
    /// Optional percentage cap.
    pub max_disk_percent: Option<u8>,
    /// Effective hard quota.
    pub effective_max_bytes: u64,
    /// Staged bytes currently on disk.
    pub used_bytes: u64,
    /// Reserved bytes for missing chunks.
    pub reserved_bytes: u64,
    /// Distinct staged chunks.
    pub chunks: u64,
    /// Active operations.
    pub active_operations: u64,
    /// Maximum concurrent transfers.
    pub max_concurrent_transfers: u32,
    /// TTL seconds.
    pub ttl_secs: u64,
    /// Cleanup interval seconds.
    pub cleanup_interval_secs: u64,
    /// Peak used+reserved bytes.
    pub peak_bytes: u64,
    /// Cleanup passes performed.
    pub cleanup_runs: u64,
    /// Chunks removed by TTL/cleanup/success.
    pub evicted_chunks: u64,
    /// Bytes removed.
    pub bytes_evicted: u64,
}

fn filesystem_total_bytes(path: &Path) -> Result<u64, StagingError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| StagingError::Invalid("staging path contains NUL".into()))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if result != 0 {
        return Err(StagingError::Io(format!(
            "cannot stat staging filesystem {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok((stat.f_frsize as u64).saturating_mul(stat.f_blocks as u64))
}

fn filesystem_available_bytes(path: &Path) -> Result<u64, StagingError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| StagingError::Invalid("staging path contains NUL".into()))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if result != 0 {
        return Err(StagingError::Io(format!(
            "cannot stat staging filesystem {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok((stat.f_frsize as u64).saturating_mul(stat.f_bavail as u64))
}

type ChunkKey = (String, ArtifactHash);

#[derive(Debug, Clone)]
struct StagedChunk {
    path: PathBuf,
    size: u64,
    refs: BTreeSet<Uuid>,
    expires_at: Timestamp,
}

#[derive(Debug, Clone)]
struct StagedOperation {
    scope: String,
    owner: String,
    owner_pid: u32,
    expires_at: Timestamp,
    needs: BTreeMap<ArtifactHash, u64>,
    touched: BTreeSet<ArtifactHash>,
}

#[derive(Debug, Clone)]
struct Reservation {
    size: u64,
    refs: BTreeSet<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct PersistedOperation {
    id: Uuid,
    scope: String,
    owner: String,
    #[serde(default)]
    owner_pid: u32,
    expires_at: Timestamp,
    needs: BTreeMap<ArtifactHash, u64>,
    touched: Vec<ArtifactHash>,
}

static ACTIVE_TEMP_PATHS: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();

fn active_temp_paths() -> &'static Mutex<BTreeSet<PathBuf>> {
    ACTIVE_TEMP_PATHS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn process_is_alive(pid: u32) -> bool {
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

fn temp_owner_pid(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    name.split('-')
        .find_map(|token| token.strip_prefix("pid")?.parse::<u32>().ok())
}

fn cleanup_stale_temp_entries(tmp_dir: &Path, ttl_secs: u64) -> Result<u64, StagingError> {
    if !tmp_dir.exists() {
        return Ok(0);
    }
    let mut active = active_temp_paths()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    active.retain(|path| path.exists());
    let now = SystemTime::now();
    let ttl = Duration::from_secs(ttl_secs.max(1));
    let mut removed = 0u64;
    let entries = fs::read_dir(tmp_dir).map_err(|error| {
        StagingError::Io(format!(
            "cannot scan staging tmp dir {}: {error}",
            tmp_dir.display()
        ))
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        let should_remove = if active.contains(&path) {
            false
        } else if let Some(pid) = temp_owner_pid(&path) {
            if pid == std::process::id() {
                true
            } else {
                !process_is_alive(pid)
            }
        } else {
            // Legacy/untagged temp file: only remove once older than TTL.
            entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= ttl)
        };
        if !should_remove {
            continue;
        }
        let result = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        match result {
            Ok(()) => {
                active.remove(&path);
                removed = removed.saturating_add(1);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(StagingError::Io(format!(
                    "cannot clean temporary path {}: {error}",
                    path.display()
                )))
            }
        }
    }
    Ok(removed)
}

struct EngineLock<'a> {
    file: &'a File,
}

impl Drop for EngineLock<'_> {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_engine_lock(file: &File) -> Result<EngineLock<'_>, StagingError> {
    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result == 0 {
            return Ok(EngineLock { file });
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(StagingError::Io(format!(
            "cannot lock staging state: {error}"
        )));
    }
}

struct StagingInner {
    root: PathBuf,
    chunks_dir: PathBuf,
    tmp_dir: PathBuf,
    ops_dir: PathBuf,
    max_bytes: u64,
    effective_max_bytes: u64,
    max_disk_percent: Option<u8>,
    min_free_bytes: u64,
    ttl_secs: u64,
    temp_ttl_secs: u64,
    max_concurrent_transfers: u32,
    cleanup_interval_secs: u64,
    persist_ops: bool,
    chunks: BTreeMap<ChunkKey, StagedChunk>,
    reservations: BTreeMap<ChunkKey, Reservation>,
    operations: BTreeMap<Uuid, StagedOperation>,
    used_bytes: u64,
    peak_bytes: u64,
    cleanup_runs: u64,
    evicted_chunks: u64,
    bytes_evicted: u64,
}

impl StagingInner {
    fn key(scope: &str, hash: ArtifactHash) -> ChunkKey {
        (scope.to_string(), hash)
    }

    fn reserved_bytes(&self) -> u64 {
        self.reservations
            .values()
            .map(|reservation| reservation.size)
            .fold(0u64, u64::saturating_add)
    }

    fn temp_bytes(&self) -> u64 {
        let Ok(entries) = fs::read_dir(&self.tmp_dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .fold(0u64, u64::saturating_add)
    }

    fn update_peak(&mut self) {
        let total = self
            .used_bytes
            .saturating_add(self.reserved_bytes())
            .saturating_add(self.temp_bytes());
        if total > self.peak_bytes {
            self.peak_bytes = total;
        }
    }

    fn evict_chunk(&mut self, key: &ChunkKey) {
        if let Some(chunk) = self.chunks.remove(key) {
            let _ = fs::remove_file(&chunk.path);
            self.used_bytes = self.used_bytes.saturating_sub(chunk.size);
        }
    }

    fn chunk_path(&self, scope: &str, hash: &ArtifactHash) -> PathBuf {
        let hex = hash.to_hex();
        self.chunks_dir.join(scope).join(&hex[..2]).join(hex)
    }

    fn remove_reservation_ref(&mut self, op_id: Uuid) {
        let keys: Vec<ChunkKey> = self
            .reservations
            .iter_mut()
            .filter_map(|(key, reservation)| {
                if reservation.refs.remove(&op_id) {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in keys {
            if self
                .reservations
                .get(&key)
                .is_some_and(|reservation| reservation.refs.is_empty())
            {
                self.reservations.remove(&key);
            }
        }
    }

    fn cleanup_locked(&mut self, now: Timestamp) -> StagingCleanupReport {
        let expired_ops: Vec<Uuid> = self
            .operations
            .iter()
            .filter_map(|(id, op)| (now >= op.expires_at).then_some(*id))
            .collect();
        let mut expired_operations = 0u64;
        for op_id in expired_ops {
            if let Some(op) = self.operations.remove(&op_id) {
                expired_operations = expired_operations.saturating_add(1);
                self.remove_reservation_ref(op_id);
                for hash in &op.touched {
                    let key = (op.scope.clone(), *hash);
                    if let Some(chunk) = self.chunks.get_mut(&key) {
                        chunk.refs.remove(&op_id);
                        if chunk.refs.is_empty() {
                            chunk.expires_at = chunk.expires_at.min(now);
                        }
                    }
                }
                if self.persist_ops {
                    let _ = fs::remove_file(self.ops_dir.join(format!("{op_id}.json")));
                }
            }
        }
        let expired_chunks: Vec<ChunkKey> = self
            .chunks
            .iter()
            .filter_map(|(key, chunk)| {
                (chunk.refs.is_empty() && now >= chunk.expires_at).then_some(key.clone())
            })
            .collect();
        let mut chunks_removed = 0u64;
        let mut bytes_reclaimed = 0u64;
        for key in expired_chunks {
            let Some(chunk) = self.chunks.get(&key).cloned() else {
                continue;
            };
            match fs::remove_file(&chunk.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => continue,
            }
            self.chunks.remove(&key);
            self.used_bytes = self.used_bytes.saturating_sub(chunk.size);
            chunks_removed = chunks_removed.saturating_add(1);
            bytes_reclaimed = bytes_reclaimed.saturating_add(chunk.size);
        }
        self.cleanup_runs = self.cleanup_runs.saturating_add(1);
        self.evicted_chunks = self.evicted_chunks.saturating_add(chunks_removed);
        self.bytes_evicted = self.bytes_evicted.saturating_add(bytes_reclaimed);
        StagingCleanupReport {
            chunks_removed,
            bytes_reclaimed,
            expired_operations,
        }
    }

    fn persist_op(&self, op_id: Uuid, op: &StagedOperation) -> Result<(), StagingError> {
        if !self.persist_ops {
            return Ok(());
        }
        ensure_shared_dir(&self.ops_dir)
            .map_err(|error| StagingError::Io(format!("cannot create staging ops dir: {error}")))?;
        let persisted = PersistedOperation {
            id: op_id,
            scope: op.scope.clone(),
            owner: op.owner.clone(),
            owner_pid: op.owner_pid,
            expires_at: op.expires_at,
            needs: op.needs.clone(),
            touched: op.touched.iter().copied().collect(),
        };
        let bytes = serde_json::to_vec(&persisted)
            .map_err(|error| StagingError::Io(format!("cannot serialize staging op: {error}")))?;
        write_atomic_shared(&self.ops_dir.join(format!("{op_id}.json")), &bytes)
            .map_err(|error| StagingError::Io(format!("cannot write staging op: {error}")))
    }

    fn chunk_file_path(&self, scope: &str, hash: &ArtifactHash) -> PathBuf {
        self.chunks_dir
            .join(scope)
            .join(&hash.to_hex()[..2])
            .join(hash.to_hex())
    }

    /// Cross-process recovery/sync: reload live operation records from disk,
    /// remove dead/expired records, adopt chunks written by other processes,
    /// and rebuild chunk refs/reservations so cleanup never deletes chunks
    /// still referenced by a live process.
    fn reload_disk_ops(&mut self, now: Timestamp) -> Result<(), StagingError> {
        if !self.persist_ops {
            return Ok(());
        }
        let mut loaded: BTreeMap<Uuid, StagedOperation> = BTreeMap::new();
        if self.ops_dir.exists() {
            if let Ok(entries) = fs::read_dir(&self.ops_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                        continue;
                    }
                    let bytes = match fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(_) => continue,
                    };
                    let persisted: PersistedOperation = match serde_json::from_slice(&bytes) {
                        Ok(persisted) => persisted,
                        Err(_) => {
                            let _ = fs::remove_file(&path);
                            continue;
                        }
                    };
                    let expected_name = format!("{}.json", persisted.id);
                    if path.file_name().and_then(|name| name.to_str()) != Some(&expected_name) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    let alive = process_is_alive(persisted.owner_pid);
                    let expired = now >= persisted.expires_at;
                    if !alive || expired {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    validate_scope(&persisted.scope)?;
                    loaded.insert(
                        persisted.id,
                        StagedOperation {
                            scope: persisted.scope,
                            owner: persisted.owner,
                            owner_pid: persisted.owner_pid,
                            expires_at: persisted.expires_at,
                            needs: persisted.needs,
                            touched: persisted.touched.into_iter().collect(),
                        },
                    );
                }
            }
        }
        // Remove chunks whose backing files vanished and clear process-local
        // refs before rebuilding from the cross-process operation records.
        let missing: Vec<ChunkKey> = self
            .chunks
            .iter()
            .filter_map(|(key, chunk)| (!chunk.path.is_file()).then_some(key.clone()))
            .collect();
        for key in missing {
            if let Some(chunk) = self.chunks.remove(&key) {
                self.used_bytes = self.used_bytes.saturating_sub(chunk.size);
            }
        }
        for chunk in self.chunks.values_mut() {
            chunk.refs.clear();
        }
        self.reservations.clear();
        for (op_id, op) in &loaded {
            for hash in &op.touched {
                let key = (op.scope.clone(), *hash);
                if !self.chunks.contains_key(&key) {
                    let path = self.chunk_file_path(&op.scope, hash);
                    if let Ok(metadata) = fs::metadata(&path) {
                        if metadata.is_file()
                            && metadata.len() > 0
                            && metadata.len() <= HARD_MAX_CHUNK_BYTES
                        {
                            let size = metadata.len();
                            self.used_bytes = self.used_bytes.saturating_add(size);
                            self.chunks.insert(
                                key.clone(),
                                StagedChunk {
                                    path,
                                    size,
                                    refs: BTreeSet::new(),
                                    expires_at: op.expires_at,
                                },
                            );
                        }
                    }
                }
                if let Some(chunk) = self.chunks.get_mut(&key) {
                    chunk.refs.insert(*op_id);
                    if op.expires_at > chunk.expires_at {
                        chunk.expires_at = op.expires_at;
                    }
                }
            }
            for (hash, len) in &op.needs {
                let key = (op.scope.clone(), *hash);
                if self.chunks.contains_key(&key) {
                    continue;
                }
                let reservation = self.reservations.entry(key).or_insert_with(|| Reservation {
                    size: *len,
                    refs: BTreeSet::new(),
                });
                if reservation.size != *len {
                    return Err(StagingError::Corrupt(
                        "cross-process staging reservation size conflict".into(),
                    ));
                }
                reservation.refs.insert(*op_id);
            }
        }
        self.operations = loaded;
        Ok(())
    }
}

/// Shared staging engine (synchronous internals protected by a mutex).
pub struct StagingEngine {
    clock: StagingClock,
    inner: Mutex<StagingInner>,
    lock_file: Option<File>,
}

impl std::fmt::Debug for StagingEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagingEngine")
            .field(
                "root",
                &self.inner.lock().ok().map(|inner| inner.root.clone()),
            )
            .finish()
    }
}

impl StagingEngine {
    /// Opens/creates the staging root with the requested startup mode.
    pub fn open(
        root: impl Into<PathBuf>,
        config: StagingEngineConfig,
        clock: StagingClock,
        mode: StagingMode,
    ) -> Result<Self, StagingError> {
        config.validate()?;
        let root = root.into();
        if matches!(mode, StagingMode::Ephemeral) && root.exists() {
            cleanup_files_recursive(&root)
                .map_err(|error| StagingError::Io(format!("cannot clean staging root: {error}")))?;
        }
        let chunks_dir = root.join("chunks");
        let tmp_dir = root.join("tmp");
        let ops_dir = root.join("ops");
        for dir in [&root, &chunks_dir, &tmp_dir, &ops_dir] {
            ensure_shared_dir(dir).map_err(|error| {
                StagingError::Io(format!(
                    "cannot create staging directory {}: {error}",
                    dir.display()
                ))
            })?;
        }
        let effective_max_bytes = match config.max_disk_percent {
            Some(percent) => {
                let total = filesystem_total_bytes(&root)?;
                let percent_budget = total.saturating_mul(u64::from(percent)) / 100;
                if config.max_bytes == 0 {
                    percent_budget
                } else {
                    config.max_bytes.min(percent_budget)
                }
            }
            None => config.max_bytes,
        };
        if effective_max_bytes == 0 {
            return Err(StagingError::Invalid(
                "staging effective quota resolves to zero bytes".into(),
            ));
        }
        let persist_ops = matches!(mode, StagingMode::Persistent);
        let now = clock();
        let mut chunks = BTreeMap::new();
        let mut used_bytes = 0u64;
        let lock_file = if persist_ops {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o660)
                .open(root.join(".lock"))
                .map_err(|error| {
                    StagingError::Io(format!(
                        "cannot open staging lock {}: {error}",
                        root.join(".lock").display()
                    ))
                })?;
            Some(file)
        } else {
            None
        };
        let startup_lock = lock_file.as_ref().map(acquire_engine_lock).transpose()?;
        if persist_ops {
            // Persistent crash recovery is non-destructive for live
            // processes: remove only stale/dead-owned temp files and op
            // records, and retain verified chunks until TTL expiry.
            cleanup_stale_temp_entries(&tmp_dir, config.temp_ttl_secs)?;
            if let Ok(scopes) = fs::read_dir(&chunks_dir) {
                for scope_entry in scopes.flatten() {
                    let scope_path = scope_entry.path();
                    let Some(scope) = scope_path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !scope_path.is_dir() {
                        continue;
                    }
                    let Ok(shards) = fs::read_dir(&scope_path) else {
                        continue;
                    };
                    for shard in shards.flatten() {
                        let shard_path = shard.path();
                        let Ok(files) = fs::read_dir(&shard_path) else {
                            continue;
                        };
                        for file_entry in files.flatten() {
                            let path = file_entry.path();
                            if !path.is_file() {
                                continue;
                            }
                            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                                let _ = fs::remove_file(&path);
                                continue;
                            };
                            let Ok(hash) = ArtifactHash::parse_hex(name) else {
                                let _ = fs::remove_file(&path);
                                continue;
                            };
                            // Bound startup inspection by stat size and stream
                            // the hash in fixed-size buffers; never fs::read an
                            // arbitrarily large/untrusted file into memory.
                            let size = match fs::metadata(&path) {
                                Ok(metadata) => metadata.len(),
                                Err(_) => continue,
                            };
                            if size == 0 || size > HARD_MAX_CHUNK_BYTES {
                                let _ = fs::remove_file(&path);
                                continue;
                            }
                            let mut file = match File::open(&path) {
                                Ok(file) => file,
                                Err(_) => continue,
                            };
                            let mut hasher = blake3::Hasher::new();
                            let mut buffer = [0u8; 64 * 1024];
                            let mut total = 0u64;
                            let mut read_ok = true;
                            loop {
                                match file.read(&mut buffer) {
                                    Ok(0) => break,
                                    Ok(read) => {
                                        total = total.saturating_add(read as u64);
                                        if total > size {
                                            read_ok = false;
                                            break;
                                        }
                                        hasher.update(&buffer[..read]);
                                    }
                                    Err(_) => {
                                        read_ok = false;
                                        break;
                                    }
                                }
                            }
                            let digest = *hasher.finalize().as_bytes();
                            if !read_ok || total != size || ArtifactHash::from_bytes(digest) != hash
                            {
                                let _ = fs::remove_file(&path);
                                continue;
                            }
                            let expires_at = now
                                + chrono::Duration::seconds(
                                    i64::try_from(config.ttl_secs).unwrap_or(i64::MAX),
                                );
                            used_bytes = used_bytes.saturating_add(size);
                            chunks.insert(
                                (scope.to_string(), hash),
                                StagedChunk {
                                    path,
                                    size,
                                    refs: BTreeSet::new(),
                                    expires_at,
                                },
                            );
                        }
                    }
                }
            }
        }
        let mut inner = StagingInner {
            root,
            chunks_dir,
            tmp_dir,
            ops_dir,
            max_bytes: config.max_bytes,
            effective_max_bytes,
            max_disk_percent: config.max_disk_percent,
            min_free_bytes: config.min_free_bytes,
            ttl_secs: config.ttl_secs,
            temp_ttl_secs: config.temp_ttl_secs,
            max_concurrent_transfers: config.max_concurrent_transfers,
            cleanup_interval_secs: config.cleanup_interval_secs,
            persist_ops,
            chunks,
            reservations: BTreeMap::new(),
            operations: BTreeMap::new(),
            used_bytes,
            peak_bytes: used_bytes,
            cleanup_runs: 0,
            evicted_chunks: 0,
            bytes_evicted: 0,
        };
        if persist_ops {
            inner.reload_disk_ops(now)?;
        }
        drop(startup_lock);
        Ok(Self {
            clock,
            inner: Mutex::new(inner),
            lock_file,
        })
    }

    fn engine_lock(&self) -> Result<Option<EngineLock<'_>>, StagingError> {
        self.lock_file.as_ref().map(acquire_engine_lock).transpose()
    }

    /// Staging root path.
    pub fn root(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .root
            .clone()
    }

    /// Path of a staged chunk (tests/diagnostics).
    pub fn chunk_file(&self, scope: &str, hash: &ArtifactHash) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .chunk_path(scope, hash)
    }

    /// Disk preflight against configured minimum free bytes.
    pub fn check_disk_preflight(
        &self,
        required_bytes: u64,
        available_bytes: u64,
    ) -> Result<(), StagingError> {
        let min_free = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .min_free_bytes;
        let required = required_bytes.saturating_add(min_free);
        if available_bytes < required {
            return Err(StagingError::Quota(format!(
                "insufficient disk space: need {required} bytes (including {min_free} reserve), {available_bytes} available"
            )));
        }
        Ok(())
    }

    /// Free bytes available on the staging filesystem.
    pub fn available_bytes(&self) -> Result<u64, StagingError> {
        let root = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .root
            .clone();
        filesystem_available_bytes(&root)
    }

    /// Effective hard quota.
    pub fn effective_max_bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .effective_max_bytes
    }

    /// Minimum free bytes reserve.
    pub fn min_free_bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .min_free_bytes
    }

    /// Starts an operation reserving quota for missing chunks.
    pub fn acquire_operation(
        &self,
        scope: &str,
        owner: &str,
        needs: &[(ArtifactHash, u64)],
    ) -> Result<StorePathStageLease, StagingError> {
        validate_scope(scope)?;
        validate_owner(owner)?;
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        let _ = inner.cleanup_locked(now);
        let active_ops = inner
            .operations
            .values()
            .filter(|op| now < op.expires_at)
            .count();
        if active_ops >= inner.max_concurrent_transfers as usize {
            return Err(StagingError::Busy(
                "staging concurrent transfer limit reached".into(),
            ));
        }
        let mut unique: BTreeMap<ArtifactHash, u64> = BTreeMap::new();
        for (hash, raw_len) in needs {
            if *raw_len == 0 {
                return Err(StagingError::Invalid(
                    "staging chunk raw_len must be greater than zero".into(),
                ));
            }
            if let Some(existing) = unique.get(hash) {
                if *existing != *raw_len {
                    return Err(StagingError::Invalid(
                        "staging needs contain conflicting chunk lengths".into(),
                    ));
                }
            } else {
                unique.insert(*hash, *raw_len);
            }
        }
        let op_id = Uuid::new_v4();
        let expires_at =
            now + chrono::Duration::seconds(i64::try_from(inner.ttl_secs).unwrap_or(i64::MAX));
        let mut new_bytes = 0u64;
        let mut available = Vec::new();
        for (hash, len) in &unique {
            let key = StagingInner::key(scope, *hash);
            let chunk_exists = inner
                .chunks
                .get(&key)
                .is_some_and(|chunk| chunk.size == *len && chunk.path.is_file());
            if !chunk_exists && inner.chunks.contains_key(&key) {
                return Err(StagingError::Corrupt(
                    "staged chunk metadata/file mismatch".into(),
                ));
            }
            if chunk_exists {
                available.push(*hash);
            } else if let Some(reservation) = inner.reservations.get(&key) {
                if reservation.size != *len {
                    return Err(StagingError::Invalid(
                        "staging reservation size conflict".into(),
                    ));
                }
            } else {
                new_bytes = new_bytes.saturating_add(*len);
            }
        }
        let temp_bytes = inner.temp_bytes();
        let used_and_reserved = inner
            .used_bytes
            .saturating_add(inner.reserved_bytes())
            .saturating_add(temp_bytes);
        if used_and_reserved.saturating_add(new_bytes) > inner.effective_max_bytes {
            return Err(StagingError::Quota(format!(
                "staging quota exceeded: used {} + reserved {} + temp {} + new {} > {}",
                inner.used_bytes,
                inner.reserved_bytes(),
                temp_bytes,
                new_bytes,
                inner.effective_max_bytes
            )));
        }
        let mut op = StagedOperation {
            scope: scope.to_string(),
            owner: owner.to_string(),
            owner_pid: std::process::id(),
            expires_at,
            needs: unique.clone(),
            touched: BTreeSet::new(),
        };
        let mut reserved_for_lease = 0u64;
        for (hash, len) in &unique {
            let key = StagingInner::key(scope, *hash);
            if available.contains(hash) {
                if let Some(chunk) = inner.chunks.get_mut(&key) {
                    chunk.refs.insert(op_id);
                    if expires_at > chunk.expires_at {
                        chunk.expires_at = expires_at;
                    }
                }
                op.touched.insert(*hash);
            } else {
                reserved_for_lease = reserved_for_lease.saturating_add(*len);
                let reservation = inner
                    .reservations
                    .entry(key)
                    .or_insert_with(|| Reservation {
                        size: *len,
                        refs: BTreeSet::new(),
                    });
                reservation.refs.insert(op_id);
            }
        }
        inner.persist_op(op_id, &op)?;
        inner.operations.insert(op_id, op);
        inner.update_peak();
        Ok(StorePathStageLease {
            id: op_id.to_string(),
            scope: scope.to_string(),
            expires_at,
            available_chunks: available,
            reserved_bytes: reserved_for_lease,
        })
    }

    /// Stores one verified raw chunk.
    pub fn put_chunk(
        &self,
        lease: &StorePathStageLease,
        content_hash: &ArtifactHash,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), StagingError> {
        validate_scope(&lease.scope)?;
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        if data.is_empty() || data.len() as u64 > max_chunk_bytes {
            return Err(StagingError::Limit(format!(
                "staged chunk length {} is outside 1..={max_chunk_bytes}",
                data.len()
            )));
        }
        let actual = ArtifactHash::of_bytes(data);
        if &actual != content_hash {
            return Err(StagingError::HashMismatch {
                expected: content_hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        let lease_id: Uuid = lease
            .id
            .parse()
            .map_err(|_| StagingError::Invalid("staging lease id is invalid".into()))?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        let op = inner
            .operations
            .get(&lease_id)
            .cloned()
            .ok_or_else(|| StagingError::Expired("staging operation is not active".into()))?;
        if op.owner_pid != std::process::id() {
            return Err(StagingError::Expired(
                "staging lease belongs to another process".into(),
            ));
        }
        if op.scope != lease.scope {
            return Err(StagingError::Invalid("staging lease scope mismatch".into()));
        }
        if now >= op.expires_at {
            return Err(StagingError::Expired(
                "staging operation lease expired".into(),
            ));
        }
        let expected_len = *op.needs.get(content_hash).ok_or_else(|| {
            StagingError::Invalid("chunk was not requested by this staging operation".into())
        })?;
        if expected_len != data.len() as u64 {
            return Err(StagingError::HashMismatch {
                expected: format!("{expected_len} bytes"),
                actual: format!("{} bytes", data.len()),
            });
        }
        let key = StagingInner::key(&lease.scope, *content_hash);
        let need_write = match inner.chunks.get(&key) {
            Some(chunk) => {
                if chunk.size != data.len() as u64 || !chunk.path.is_file() {
                    let old_size = chunk.size;
                    if chunk.path.is_file() {
                        let _ = fs::remove_file(&chunk.path);
                    }
                    inner.used_bytes = inner.used_bytes.saturating_sub(old_size);
                    inner.chunks.remove(&key);
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        if need_write {
            let temp_bytes = inner.temp_bytes();
            if inner
                .used_bytes
                .saturating_add(temp_bytes)
                .saturating_add(data.len() as u64)
                > inner.effective_max_bytes
            {
                return Err(StagingError::Quota(
                    "staging quota exceeded while writing chunk".into(),
                ));
            }
            let path = inner.chunk_path(&lease.scope, content_hash);
            if let Some(parent) = path.parent() {
                ensure_shared_dir(parent).map_err(|error| {
                    StagingError::Io(format!("cannot create chunk directory: {error}"))
                })?;
            }
            write_atomic_shared(&path, data)
                .map_err(|error| StagingError::Io(format!("cannot write staged chunk: {error}")))?;
            inner.chunks.insert(
                key.clone(),
                StagedChunk {
                    path,
                    size: data.len() as u64,
                    refs: BTreeSet::from([lease_id]),
                    expires_at: op.expires_at,
                },
            );
            inner.used_bytes = inner.used_bytes.saturating_add(data.len() as u64);
        } else if let Some(chunk) = inner.chunks.get_mut(&key) {
            chunk.refs.insert(lease_id);
            if op.expires_at > chunk.expires_at {
                chunk.expires_at = op.expires_at;
            }
        }
        if let Some(reservation) = inner.reservations.get(&key) {
            if reservation.size != data.len() as u64 {
                return Err(StagingError::Invalid(
                    "staging reservation length mismatch".into(),
                ));
            }
        }
        inner.reservations.remove(&key);
        if let Some(operation) = inner.operations.get_mut(&lease_id) {
            operation.touched.insert(*content_hash);
            operation.needs.remove(content_hash);
            let snapshot = operation.clone();
            inner.persist_op(lease_id, &snapshot)?;
        }
        inner.update_peak();
        Ok(())
    }

    /// Reads and verifies one staged chunk (`Ok(None)` when absent).
    pub fn get_chunk(
        &self,
        scope: &str,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StagingError> {
        validate_scope(scope)?;
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        let key = StagingInner::key(scope, *content_hash);
        let Some(chunk) = inner.chunks.get(&key).cloned() else {
            return Ok(None);
        };
        if chunk.size > max_bytes {
            return Err(StagingError::Limit(format!(
                "staged chunk size {} exceeds {max_bytes}",
                chunk.size
            )));
        }
        let data = match fs::read(&chunk.path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                inner.chunks.remove(&key);
                inner.used_bytes = inner.used_bytes.saturating_sub(chunk.size);
                return Ok(None);
            }
            Err(error) => {
                return Err(StagingError::Io(format!(
                    "cannot read staged chunk: {error}"
                )))
            }
        };
        let actual = ArtifactHash::of_bytes(&data);
        if data.len() as u64 != chunk.size || actual != *content_hash {
            let _ = fs::remove_file(&chunk.path);
            inner.chunks.remove(&key);
            inner.used_bytes = inner.used_bytes.saturating_sub(chunk.size);
            return Err(StagingError::HashMismatch {
                expected: format!("{} / {} bytes", content_hash.to_hex(), chunk.size),
                actual: format!("{} / {} bytes", actual.to_hex(), data.len()),
            });
        }
        Ok(Some(data))
    }

    /// Assembles a NAR from staged chunks, verifying each chunk and the final
    /// SHA-256/size.
    pub fn assemble_nar(
        &self,
        scope: &str,
        nar_hash: NixSha256,
        nar_size: u64,
        descriptors: &[(ArtifactHash, u64)],
        destination: &Path,
        max_chunk_bytes: u64,
    ) -> Result<(), StagingError> {
        validate_scope(scope)?;
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        let mut output = fs::File::create(destination).map_err(|error| {
            StagingError::Io(format!(
                "cannot create assembled NAR {}: {error}",
                destination.display()
            ))
        })?;
        let result = (|| -> Result<(), StagingError> {
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            for (content_hash, raw_len) in descriptors {
                if *raw_len > max_chunk_bytes {
                    return Err(StagingError::Limit(format!(
                        "manifest chunk raw_len {raw_len} exceeds limit"
                    )));
                }
                let key = StagingInner::key(scope, *content_hash);
                let Some((staged_path, staged_size)) = inner
                    .chunks
                    .get(&key)
                    .map(|chunk| (chunk.path.clone(), chunk.size))
                else {
                    return Err(StagingError::Missing(format!(
                        "chunk {} is missing from staging",
                        content_hash.to_hex()
                    )));
                };
                if staged_size != *raw_len {
                    inner.evict_chunk(&key);
                    return Err(StagingError::HashMismatch {
                        expected: format!("{raw_len} bytes"),
                        actual: format!("{staged_size} bytes"),
                    });
                }
                let data = match fs::read(&staged_path) {
                    Ok(data) => data,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        inner.evict_chunk(&key);
                        return Err(StagingError::Missing(format!(
                            "staged chunk {} disappeared during assembly",
                            content_hash.to_hex()
                        )));
                    }
                    Err(error) => {
                        return Err(StagingError::Io(format!(
                            "cannot read staged chunk during assembly: {error}"
                        )))
                    }
                };
                if data.len() as u64 != *raw_len {
                    inner.evict_chunk(&key);
                    return Err(StagingError::HashMismatch {
                        expected: format!("{raw_len} bytes"),
                        actual: format!("{} bytes", data.len()),
                    });
                }
                let actual = ArtifactHash::of_bytes(&data);
                if actual != *content_hash {
                    inner.evict_chunk(&key);
                    return Err(StagingError::HashMismatch {
                        expected: content_hash.to_hex(),
                        actual: actual.to_hex(),
                    });
                }
                let used_with_temp = inner
                    .used_bytes
                    .saturating_add(inner.reserved_bytes())
                    .saturating_add(inner.temp_bytes());
                if used_with_temp.saturating_add(data.len() as u64) > inner.effective_max_bytes {
                    return Err(StagingError::Quota(
                        "staging quota exceeded while assembling NAR".into(),
                    ));
                }
                hasher.update(&data);
                total = total.saturating_add(data.len() as u64);
                output.write_all(&data).map_err(|error| {
                    StagingError::Io(format!("cannot write assembled NAR: {error}"))
                })?;
            }
            let digest = hasher.finalize();
            let mut bytes = [0u8; 32];
            bytes.copy_from_slice(&digest);
            let actual = NixSha256::from_bytes(bytes);
            if total != nar_size || actual != nar_hash {
                return Err(StagingError::HashMismatch {
                    expected: format!("{nar_hash} / {nar_size} bytes"),
                    actual: format!("{actual} / {total} bytes"),
                });
            }
            output.flush().map_err(|error| {
                StagingError::Io(format!("cannot flush assembled NAR: {error}"))
            })?;
            output
                .sync_all()
                .map_err(|error| StagingError::Io(format!("cannot sync assembled NAR: {error}")))?;
            Ok(())
        })();
        drop(output);
        if result.is_err() {
            let _ = fs::remove_file(destination);
        }
        result
    }

    /// Releases an operation after successful import.
    pub fn finish_success(
        &self,
        lease: &StorePathStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<StorePathStageRelease, StagingError> {
        let lease_id: Uuid = lease
            .id
            .parse()
            .map_err(|_| StagingError::Invalid("staging lease id is invalid".into()))?;
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        let imported: BTreeSet<ArtifactHash> = imported_hashes.iter().copied().collect();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        let Some(op) = inner.operations.remove(&lease_id) else {
            return Ok(StorePathStageRelease {
                chunks_reclaimed: 0,
                bytes_reclaimed: 0,
                remaining_used_bytes: inner.used_bytes,
            });
        };
        inner.remove_reservation_ref(lease_id);
        let mut chunks_reclaimed = 0u64;
        let mut bytes_reclaimed = 0u64;
        let mut cleanup_error: Option<StagingError> = None;
        let retention_expires =
            now + chrono::Duration::seconds(i64::try_from(inner.ttl_secs).unwrap_or(i64::MAX));
        for hash in &op.touched {
            let key = StagingInner::key(&op.scope, *hash);
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.refs.remove(&lease_id);
                if imported.contains(hash) && chunk.refs.is_empty() {
                    match fs::remove_file(&chunk.path) {
                        Ok(()) => {
                            let size = chunk.size;
                            inner.chunks.remove(&key);
                            inner.used_bytes = inner.used_bytes.saturating_sub(size);
                            chunks_reclaimed = chunks_reclaimed.saturating_add(1);
                            bytes_reclaimed = bytes_reclaimed.saturating_add(size);
                            inner.evicted_chunks = inner.evicted_chunks.saturating_add(1);
                            inner.bytes_evicted = inner.bytes_evicted.saturating_add(size);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            let size = chunk.size;
                            inner.chunks.remove(&key);
                            inner.used_bytes = inner.used_bytes.saturating_sub(size);
                            chunks_reclaimed = chunks_reclaimed.saturating_add(1);
                            bytes_reclaimed = bytes_reclaimed.saturating_add(size);
                        }
                        Err(error) => {
                            chunk.expires_at = now;
                            cleanup_error.get_or_insert_with(|| {
                                StagingError::Io(format!("cannot purge staged chunk: {error}"))
                            });
                        }
                    }
                } else if chunk.refs.is_empty() {
                    chunk.expires_at = retention_expires;
                }
            }
        }
        if inner.persist_ops {
            let _ = fs::remove_file(inner.ops_dir.join(format!("{lease_id}.json")));
        }
        let remaining_used_bytes = inner.used_bytes;
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok(StorePathStageRelease {
            chunks_reclaimed,
            bytes_reclaimed,
            remaining_used_bytes,
        })
    }

    /// Releases an operation after failure/cancel, keeping resumable chunks.
    pub fn finish_failure(&self, lease: &StorePathStageLease) -> Result<(), StagingError> {
        let lease_id: Uuid = lease
            .id
            .parse()
            .map_err(|_| StagingError::Invalid("staging lease id is invalid".into()))?;
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        let Some(op) = inner.operations.remove(&lease_id) else {
            return Ok(());
        };
        inner.remove_reservation_ref(lease_id);
        let expires =
            now + chrono::Duration::seconds(i64::try_from(inner.ttl_secs).unwrap_or(i64::MAX));
        for hash in &op.touched {
            let key = StagingInner::key(&op.scope, *hash);
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.refs.remove(&lease_id);
                if chunk.refs.is_empty() {
                    chunk.expires_at = expires;
                }
            }
        }
        if inner.persist_ops {
            let _ = fs::remove_file(inner.ops_dir.join(format!("{lease_id}.json")));
        }
        Ok(())
    }

    /// Expires TTL operations and chunks.
    pub fn cleanup_expired(&self) -> Result<StagingCleanupReport, StagingError> {
        let now = (self.clock)();
        let _lock = self.engine_lock()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.reload_disk_ops(now)?;
        Ok(inner.cleanup_locked(now))
    }

    /// Current stats snapshot.
    pub fn stats(&self) -> StagingStats {
        let now = (self.clock)();
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        StagingStats {
            max_bytes: inner.max_bytes,
            max_disk_percent: inner.max_disk_percent,
            effective_max_bytes: inner.effective_max_bytes,
            used_bytes: inner.used_bytes.saturating_add(inner.temp_bytes()),
            reserved_bytes: inner.reserved_bytes(),
            chunks: inner.chunks.len() as u64,
            active_operations: inner
                .operations
                .values()
                .filter(|op| now < op.expires_at)
                .count() as u64,
            max_concurrent_transfers: inner.max_concurrent_transfers,
            ttl_secs: inner.ttl_secs,
            cleanup_interval_secs: inner.cleanup_interval_secs,
            peak_bytes: inner.peak_bytes,
            cleanup_runs: inner.cleanup_runs,
            evicted_chunks: inner.evicted_chunks,
            bytes_evicted: inner.bytes_evicted,
        }
    }

    /// Creates a unique temporary file path under `staging/tmp`.
    pub fn create_temp_path(&self, prefix: &str) -> Result<PathBuf, StagingError> {
        validate_label_token("temp prefix", prefix)?;
        let tmp_dir = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tmp_dir
            .clone();
        ensure_shared_dir(&tmp_dir)
            .map_err(|error| StagingError::Io(format!("cannot create staging tmp dir: {error}")))?;
        let path = tmp_dir.join(format!(
            "{prefix}-pid{}-{}.tmp",
            std::process::id(),
            Uuid::new_v4()
        ));
        active_temp_paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path.clone());
        Ok(path)
    }

    /// Removes a temporary file strictly inside `staging/tmp`.
    pub fn remove_temp_path(&self, path: &Path) -> Result<(), StagingError> {
        let tmp_dir = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tmp_dir
            .clone();
        if path.parent() != Some(tmp_dir.as_path()) {
            return Err(StagingError::Invalid(
                "temporary path is outside staging tmp directory".into(),
            ));
        }
        active_temp_paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path);
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StagingError::Io(format!(
                "cannot remove temporary file {}: {error}",
                path.display()
            ))),
        }
    }

    /// Cleans only stale/dead-owned/orphan temporary files/directories under
    /// `staging/tmp`; live in-flight artifacts of concurrent processes remain.
    pub fn cleanup_temp(&self) -> Result<u64, StagingError> {
        let _lock = self.engine_lock()?;
        let (tmp_dir, temp_ttl_secs) = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (inner.tmp_dir.clone(), inner.temp_ttl_secs)
        };
        cleanup_stale_temp_entries(&tmp_dir, temp_ttl_secs)
    }
}

fn validate_label_token(field: &str, value: &str) -> Result<(), StagingError> {
    if value.is_empty()
        || value.len() > 128
        || value.trim() != value
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(StagingError::Invalid(format!(
            "{field} must be a bounded token without whitespace"
        )));
    }
    Ok(())
}

fn validate_scope(scope: &str) -> Result<(), StagingError> {
    validate_label_token("staging scope", scope)?;
    if scope.contains('/') || scope.contains('\\') || scope == "." || scope == ".." {
        return Err(StagingError::Invalid(
            "staging scope must not contain path separators".into(),
        ));
    }
    Ok(())
}

fn validate_owner(owner: &str) -> Result<(), StagingError> {
    validate_label_token("staging owner", owner)
}

struct LocalScratchFile {
    file: File,
}

impl Read for LocalScratchFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for LocalScratchFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl StorePathScratchFile for LocalScratchFile {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.file.read_at(buffer, offset)
    }

    fn write_at(&self, buffer: &[u8], offset: u64) -> std::io::Result<usize> {
        self.file.write_at(buffer, offset)
    }

    fn sync_all(&self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}

/// Local filesystem adapter for bounded temporary planning/spool files.
#[derive(Debug, Default)]
pub struct LocalStorePathScratch;

impl StorePathScratchPort for LocalStorePathScratch {
    fn create(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
        active_temp_paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path.to_path_buf());
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o660)
            .open(path)
        {
            Ok(file) => file,
            Err(error) => {
                active_temp_paths()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(path);
                return Err(error);
            }
        };
        Ok(Box::new(LocalScratchFile { file }))
    }

    fn open_read_write(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Box::new(LocalScratchFile { file }))
    }

    fn open_read(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
        let file = File::open(path)?;
        Ok(Box::new(LocalScratchFile { file }))
    }

    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        active_temp_paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path);
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Async `StorePathStagingPort` implementation over the shared engine.
pub struct LocalStorePathStaging {
    engine: StagingEngine,
}

impl LocalStorePathStaging {
    /// Opens a core (persistent) staging adapter.
    pub fn open(
        root: impl Into<PathBuf>,
        config: StagingEngineConfig,
        clock: StagingClock,
    ) -> Result<Self, StagingError> {
        Ok(Self {
            engine: StagingEngine::open(root, config, clock, StagingMode::Persistent)?,
        })
    }

    /// Opens a cache (ephemeral) staging adapter.
    pub fn open_ephemeral(
        root: impl Into<PathBuf>,
        config: StagingEngineConfig,
        clock: StagingClock,
    ) -> Result<Self, StagingError> {
        Ok(Self {
            engine: StagingEngine::open(root, config, clock, StagingMode::Ephemeral)?,
        })
    }

    /// Underlying engine (tests/diagnostics).
    pub fn engine(&self) -> &StagingEngine {
        &self.engine
    }
}

#[async_trait]
impl StorePathStagingPort for LocalStorePathStaging {
    fn scratch(&self) -> Arc<dyn StorePathScratchPort> {
        Arc::new(LocalStorePathScratch)
    }

    async fn acquire_operation(
        &self,
        scope: &str,
        owner: &str,
        needs: &[StorePathStageChunkNeed],
    ) -> Result<StorePathStageLease, StorePathError> {
        let pairs: Vec<(ArtifactHash, u64)> = needs
            .iter()
            .map(|need| (need.content_hash, need.raw_len))
            .collect();
        self.engine
            .acquire_operation(scope, owner, &pairs)
            .map_err(StorePathError::from)
    }

    async fn put_chunk(
        &self,
        lease: &StorePathStageLease,
        content_hash: &ArtifactHash,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), StorePathError> {
        self.engine
            .put_chunk(lease, content_hash, data, max_chunk_bytes)
            .map_err(StorePathError::from)
    }

    async fn get_chunk(
        &self,
        scope: &str,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StorePathError> {
        self.engine
            .get_chunk(scope, content_hash, max_bytes)
            .map_err(StorePathError::from)
    }

    async fn assemble_chunks(
        &self,
        scope: &str,
        manifest: &StorePathManifest,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError> {
        manifest.validate(limits)?;
        let descriptors: Vec<(ArtifactHash, u64)> = manifest
            .chunks
            .iter()
            .map(|chunk| (chunk.content_hash, chunk.raw_len))
            .collect();
        self.engine
            .assemble_nar(
                scope,
                manifest.nar_hash,
                manifest.nar_size,
                &descriptors,
                destination,
                limits.normalized_chunk_bytes(),
            )
            .map_err(StorePathError::from)
    }

    async fn finish_success(
        &self,
        lease: &StorePathStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<StorePathStageRelease, StorePathError> {
        self.engine
            .finish_success(lease, imported_hashes)
            .map_err(StorePathError::from)
    }

    async fn finish_failure(&self, lease: &StorePathStageLease) -> Result<(), StorePathError> {
        self.engine
            .finish_failure(lease)
            .map_err(StorePathError::from)
    }

    async fn cleanup_expired(&self) -> Result<(), StorePathError> {
        self.engine
            .cleanup_expired()
            .map(|_| ())
            .map_err(StorePathError::from)
    }

    async fn stats(&self) -> Result<StorePathStageStats, StorePathError> {
        let stats = self.engine.stats();
        Ok(StorePathStageStats {
            max_bytes: stats.max_bytes,
            max_disk_percent: stats.max_disk_percent,
            effective_max_bytes: stats.effective_max_bytes,
            used_bytes: stats.used_bytes,
            reserved_bytes: stats.reserved_bytes,
            chunks: stats.chunks,
            active_operations: stats.active_operations,
            max_concurrent_transfers: stats.max_concurrent_transfers,
            ttl_secs: stats.ttl_secs,
            cleanup_interval_secs: stats.cleanup_interval_secs,
        })
    }

    async fn create_temp_path(&self, prefix: &str) -> Result<PathBuf, StorePathError> {
        self.engine
            .create_temp_path(prefix)
            .map_err(StorePathError::from)
    }

    async fn remove_temp_path(&self, path: &Path) -> Result<(), StorePathError> {
        self.engine
            .remove_temp_path(path)
            .map_err(StorePathError::from)
    }

    async fn cleanup_temp(&self) -> Result<u64, StorePathError> {
        self.engine.cleanup_temp().map_err(StorePathError::from)
    }

    async fn available_bytes(&self) -> Result<u64, StorePathError> {
        self.engine.available_bytes().map_err(StorePathError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::time::from_unix_secs;

    fn clock_at(value: u64) -> (StagingClock, Arc<Mutex<Timestamp>>) {
        let slot = Arc::new(Mutex::new(from_unix_secs(value)));
        let slot_clone = slot.clone();
        (Arc::new(move || *slot_clone.lock().unwrap()), slot)
    }

    fn config(max_bytes: u64, ttl: u64) -> StagingEngineConfig {
        StagingEngineConfig {
            max_bytes,
            max_disk_percent: None,
            min_free_bytes: 0,
            ttl_secs: ttl,
            temp_ttl_secs: ttl,
            max_concurrent_transfers: 4,
            cleanup_interval_secs: 30,
        }
    }

    #[test]
    fn quota_shared_chunks_and_cleanup_after_import() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            temp.path().join("stage"),
            config(16, 60),
            clock,
            StagingMode::Ephemeral,
        )
        .unwrap();
        let a = b"aaaaaaaaaaaa".to_vec();
        let b = b"bbbbbbbbbbbb".to_vec();
        let ha = ArtifactHash::of_bytes(&a);
        let hb = ArtifactHash::of_bytes(&b);
        let lease1 = engine
            .acquire_operation("core", "op-1", &[(ha, a.len() as u64)])
            .unwrap();
        let lease2 = engine
            .acquire_operation("core", "op-2", &[(ha, a.len() as u64)])
            .unwrap();
        let too_large = engine
            .acquire_operation("core", "op-3", &[(hb, b.len() as u64)])
            .unwrap_err();
        assert!(matches!(too_large, StagingError::Quota(_)));
        engine.put_chunk(&lease1, &ha, &a, 1024).unwrap();
        engine.put_chunk(&lease2, &ha, &a, 1024).unwrap();
        let stats = engine.stats();
        assert_eq!(stats.used_bytes, 12);
        assert_eq!(stats.chunks, 1);
        let release1 = engine.finish_success(&lease1, &[ha]).unwrap();
        assert_eq!(release1.chunks_reclaimed, 0);
        assert_eq!(release1.remaining_used_bytes, 12);
        engine.finish_failure(&lease2).unwrap();
        assert_eq!(engine.stats().used_bytes, 12);
        let lease3 = engine
            .acquire_operation("core", "op-4", &[(ha, a.len() as u64)])
            .unwrap();
        assert_eq!(lease3.available_chunks, vec![ha]);
        let release3 = engine.finish_success(&lease3, &[ha]).unwrap();
        assert_eq!(release3.chunks_reclaimed, 1);
        assert_eq!(engine.stats().used_bytes, 0);
    }

    #[test]
    fn ttl_cleanup_and_ephemeral_crash_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, slot) = clock_at(100);
        let root = temp.path().join("stage");
        let engine = StagingEngine::open(
            &root,
            config(1024, 10),
            clock.clone(),
            StagingMode::Ephemeral,
        )
        .unwrap();
        let data = b"partial".to_vec();
        let hash = ArtifactHash::of_bytes(&data);
        let lease = engine
            .acquire_operation("core", "op", &[(hash, data.len() as u64)])
            .unwrap();
        engine.put_chunk(&lease, &hash, &data, 1024).unwrap();
        *slot.lock().unwrap() = from_unix_secs(111);
        let report = engine.cleanup_expired().unwrap();
        assert_eq!(report.expired_operations, 1);
        assert_eq!(report.chunks_removed, 1);
        assert_eq!(report.bytes_reclaimed, data.len() as u64);
        assert_eq!(engine.stats().used_bytes, 0);

        let chunk_path = engine.chunk_file("core", &hash);
        if let Some(parent) = chunk_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&chunk_path, b"stale").unwrap();
        drop(engine);
        let reopened =
            StagingEngine::open(&root, config(1024, 10), clock, StagingMode::Ephemeral).unwrap();
        assert!(!chunk_path.exists());
        assert_eq!(reopened.stats().used_bytes, 0);
    }

    #[test]
    fn persistent_startup_bounds_chunk_inspection_and_rejects_oversized_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("stage");
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            &root,
            config(4 * 1024 * 1024, 60),
            clock.clone(),
            StagingMode::Persistent,
        )
        .unwrap();
        drop(engine);
        let valid = b"valid chunk".to_vec();
        let valid_hash = ArtifactHash::of_bytes(&valid);
        let valid_path = root
            .join("chunks/core")
            .join(&valid_hash.to_hex()[..2])
            .join(valid_hash.to_hex());
        if let Some(parent) = valid_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&valid_path, &valid).unwrap();
        let huge = vec![0u8; HARD_MAX_CHUNK_BYTES as usize + 1];
        let huge_hash = ArtifactHash::of_bytes(&huge);
        let huge_path = root
            .join("chunks/core")
            .join(&huge_hash.to_hex()[..2])
            .join(huge_hash.to_hex());
        if let Some(parent) = huge_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&huge_path, &huge).unwrap();
        let reopened = StagingEngine::open(
            &root,
            config(4 * 1024 * 1024, 60),
            clock,
            StagingMode::Persistent,
        )
        .unwrap();
        assert!(
            !huge_path.exists(),
            "oversized chunk must not be loaded/hashed"
        );
        assert!(valid_path.exists());
        assert_eq!(reopened.stats().used_bytes, valid.len() as u64);
    }

    #[test]
    fn persistent_recovery_keeps_verified_chunks_and_drops_corrupt_or_temp() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("stage");
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            &root,
            config(1024, 60),
            clock.clone(),
            StagingMode::Persistent,
        )
        .unwrap();
        let data = b"verified-chunk".to_vec();
        let hash = ArtifactHash::of_bytes(&data);
        let lease = engine
            .acquire_operation("core", "op", &[(hash, data.len() as u64)])
            .unwrap();
        engine.put_chunk(&lease, &hash, &data, 1024).unwrap();
        let corrupt_path = root.join("chunks/core/00").join("0".repeat(64));
        if let Some(parent) = corrupt_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&corrupt_path, b"corrupt").unwrap();
        let tmp_path = root.join("tmp/orphan-pid65534-dead.tmp");
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::write(&tmp_path, b"orphan").unwrap();
        drop(engine);

        let reopened =
            StagingEngine::open(&root, config(1024, 60), clock, StagingMode::Persistent).unwrap();
        assert!(!tmp_path.exists());
        assert!(!corrupt_path.exists());
        assert_eq!(reopened.stats().used_bytes, data.len() as u64);
        let resumed = reopened
            .acquire_operation("core", "op-2", &[(hash, data.len() as u64)])
            .unwrap();
        assert_eq!(resumed.available_chunks, vec![hash]);
        assert_eq!(
            reopened.get_chunk("core", &hash, 1024).unwrap().unwrap(),
            data
        );
    }

    #[test]
    fn assemble_verifies_chunk_and_nar_hashes() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            temp.path().join("stage"),
            config(1024, 60),
            clock,
            StagingMode::Ephemeral,
        )
        .unwrap();
        let data = b"assemble-me".to_vec();
        let hash = ArtifactHash::of_bytes(&data);
        let lease = engine
            .acquire_operation("core", "op", &[(hash, data.len() as u64)])
            .unwrap();
        engine.put_chunk(&lease, &hash, &data, 1024).unwrap();
        let nar_hash = NixSha256::of_bytes(&data);
        let dest = temp.path().join("out.nar");
        engine
            .assemble_nar(
                "core",
                nar_hash,
                data.len() as u64,
                &[(hash, data.len() as u64)],
                &dest,
                1024,
            )
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let bad_dest = temp.path().join("bad.nar");
        assert!(matches!(
            engine.assemble_nar(
                "core",
                NixSha256::of_bytes(b"different"),
                data.len() as u64,
                &[(hash, data.len() as u64)],
                &bad_dest,
                1024,
            ),
            Err(StagingError::HashMismatch { .. })
        ));
        assert!(!bad_dest.exists());
        engine.finish_success(&lease, &[hash]).unwrap();
    }

    #[test]
    fn assembly_evicts_corrupt_chunk_metadata_and_temp_files_count_against_quota() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            temp.path().join("stage"),
            config(16, 60),
            clock,
            StagingMode::Ephemeral,
        )
        .unwrap();
        let data = b"0123456789".to_vec();
        let hash = ArtifactHash::of_bytes(&data);
        let lease = engine
            .acquire_operation("core", "op", &[(hash, data.len() as u64)])
            .unwrap();
        engine.put_chunk(&lease, &hash, &data, 1024).unwrap();
        let chunk_path = engine.chunk_file("core", &hash);
        std::fs::write(&chunk_path, b"corrupt").unwrap();
        let dest = temp.path().join("out.nar");
        let error = engine
            .assemble_nar(
                "core",
                NixSha256::of_bytes(&data),
                data.len() as u64,
                &[(hash, data.len() as u64)],
                &dest,
                1024,
            )
            .unwrap_err();
        assert!(matches!(error, StagingError::HashMismatch { .. }));
        assert!(!chunk_path.exists());
        assert_eq!(engine.stats().chunks, 0);
        assert_eq!(engine.stats().used_bytes, 0);
        engine.finish_success(&lease, &[hash]).unwrap();

        // A live temporary assembly consumes staging quota even before it is
        // complete; acquiring another operation must fail closed.
        let temp_path = engine.create_temp_path("assembly").unwrap();
        std::fs::write(&temp_path, vec![0u8; 12]).unwrap();
        let other = b"abcdefgh".to_vec();
        let other_hash = ArtifactHash::of_bytes(&other);
        let error = engine
            .acquire_operation("core", "op-2", &[(other_hash, other.len() as u64)])
            .unwrap_err();
        assert!(matches!(error, StagingError::Quota(_)), "{error:?}");
        assert_eq!(engine.stats().used_bytes, 12);
        engine.remove_temp_path(&temp_path).unwrap();
    }

    #[test]
    fn scratch_derived_files_stay_active_across_temp_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            temp.path().join("stage"),
            config(16, 60),
            clock,
            StagingMode::Ephemeral,
        )
        .unwrap();
        let tmp_dir = engine.inner.lock().unwrap().tmp_dir.clone();
        let path = tmp_dir.join(format!(
            "closure-spool-pid{}-derived.tmp.states",
            std::process::id()
        ));
        let scratch = LocalStorePathScratch;
        let mut file = scratch.create(&path).unwrap();
        file.write_all(b"states").unwrap();
        file.flush().unwrap();
        engine.cleanup_temp().unwrap();
        assert!(path.exists());
        drop(file);
        scratch.remove_file(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn shared_reservations_are_refcounted_once_across_operations() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            temp.path().join("stage"),
            config(16, 60),
            clock,
            StagingMode::Ephemeral,
        )
        .unwrap();
        let data = b"reserved-chunk".to_vec();
        let hash = ArtifactHash::of_bytes(&data);
        let first = engine
            .acquire_operation("core", "op-1", &[(hash, data.len() as u64)])
            .unwrap();
        let second = engine
            .acquire_operation("core", "op-2", &[(hash, data.len() as u64)])
            .unwrap();
        let stats = engine.stats();
        assert_eq!(stats.reserved_bytes, data.len() as u64);
        assert_eq!(stats.used_bytes, 0);
        engine.put_chunk(&first, &hash, &data, 1024).unwrap();
        engine.put_chunk(&second, &hash, &data, 1024).unwrap();
        let stats = engine.stats();
        assert_eq!(stats.used_bytes, data.len() as u64);
        assert_eq!(stats.chunks, 1);
        assert_eq!(stats.reserved_bytes, 0);
        engine.finish_success(&first, &[hash]).unwrap();
        assert_eq!(engine.stats().used_bytes, data.len() as u64);
        engine.finish_success(&second, &[hash]).unwrap();
        assert_eq!(engine.stats().used_bytes, 0);
    }

    #[test]
    fn temp_paths_are_confined_and_cleaned() {
        let temp = tempfile::tempdir().unwrap();
        let (clock, _) = clock_at(100);
        let engine = StagingEngine::open(
            temp.path().join("stage"),
            config(1024, 60),
            clock,
            StagingMode::Persistent,
        )
        .unwrap();
        let path = engine.create_temp_path("import").unwrap();
        std::fs::write(&path, b"temp").unwrap();
        assert!(engine.remove_temp_path(Path::new("/etc/passwd")).is_err());
        // An active temp file owned by a live process is not removed.
        assert_eq!(engine.cleanup_temp().unwrap(), 0);
        assert!(path.exists());
        let dead = temp.path().join("stage/tmp/orphan-pid65534-token.tmp");
        std::fs::write(&dead, b"stale").unwrap();
        assert_eq!(engine.cleanup_temp().unwrap(), 1);
        assert!(!dead.exists());
        assert!(path.exists());
        engine.remove_temp_path(&path).unwrap();
        assert!(!path.exists());
    }
}
