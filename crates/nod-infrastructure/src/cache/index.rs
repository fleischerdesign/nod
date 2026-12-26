//! Embedded ACID metadata index backed by `redb`.
//!
//! The index stores namespaces, active manifests, store-path mappings,
//! chunk/encoding metadata, variants, upload transactions, pins, conflicts,
//! tombstones and additive usage counters. Large chunk bytes are never stored
//! here. Schema versioning is strict: an unknown version is rejected (the
//! index is rebuildable from the object store instead of migrated).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::de::DeserializeOwned;
use serde::Serialize;

use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::NixSha256;
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheIndexPort;
use nod_domain::time::Timestamp;

/// Current metadata index schema version.
pub const CACHE_INDEX_SCHEMA_VERSION: u32 = 2;

const TABLE_META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const TABLE_NAMESPACES: TableDefinition<&str, &[u8]> = TableDefinition::new("namespaces");
const TABLE_MANIFESTS: TableDefinition<&str, &[u8]> = TableDefinition::new("manifests");
const TABLE_CHUNKS: TableDefinition<&str, &[u8]> = TableDefinition::new("chunks");
const TABLE_VARIANTS: TableDefinition<&str, &[u8]> = TableDefinition::new("variants");
const TABLE_VARIANT_URLS: TableDefinition<&str, &[u8]> = TableDefinition::new("variant_urls");
const TABLE_UPLOADS: TableDefinition<&str, &[u8]> = TableDefinition::new("uploads");
const TABLE_PINS: TableDefinition<&str, &[u8]> = TableDefinition::new("pins");
const TABLE_CONFLICTS: TableDefinition<&str, &[u8]> = TableDefinition::new("conflicts");
const TABLE_TOMBSTONES: TableDefinition<&str, &[u8]> = TableDefinition::new("tombstones");
const TABLE_METRICS: TableDefinition<&str, &[u8]> = TableDefinition::new("metrics");

const ALL_TABLES: &[&str] = &[
    "namespaces",
    "manifests",
    "chunks",
    "variants",
    "variant_urls",
    "uploads",
    "pins",
    "conflicts",
    "tombstones",
    "metrics",
];

fn index_error(context: &str, error: impl std::fmt::Display) -> NodError {
    NodError::artifact("cache.index", format!("{context}: {error}"))
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, NodError> {
    serde_json::to_vec(value).map_err(|error| index_error("cannot encode index record", error))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, NodError> {
    serde_json::from_slice(bytes).map_err(|error| index_error("cannot decode index record", error))
}

fn key2(namespace: &CacheNamespace, value: &str) -> String {
    format!("{}\0{value}", namespace.as_str())
}

fn prefix(namespace: &CacheNamespace) -> String {
    format!("{}\0", namespace.as_str())
}

fn variant_key(
    namespace: &CacheNamespace,
    nar_hash: &NixSha256,
    compression: CacheCompression,
    level: Option<i32>,
) -> String {
    format!(
        "{}\0{}\0{}\0{}",
        namespace.as_str(),
        nar_hash.to_narinfo(),
        compression.as_str(),
        level
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into())
    )
}

fn list_values<T: DeserializeOwned>(
    db: &Database,
    table_def: TableDefinition<&str, &[u8]>,
    key_prefix: Option<&str>,
) -> Result<Vec<T>, NodError> {
    let txn = db
        .begin_read()
        .map_err(|error| index_error("cannot start read transaction", error))?;
    let table = txn
        .open_table(table_def)
        .map_err(|error| index_error("cannot open index table", error))?;
    let mut out = Vec::new();
    for entry in table
        .iter()
        .map_err(|error| index_error("cannot iterate index table", error))?
    {
        let (key, value) = entry.map_err(|error| index_error("cannot read index entry", error))?;
        if let Some(prefix) = key_prefix {
            if !key.value().starts_with(prefix) {
                continue;
            }
        }
        out.push(decode::<T>(value.value())?);
    }
    Ok(out)
}

fn get_one<T: DeserializeOwned>(
    db: &Database,
    table_def: TableDefinition<&str, &[u8]>,
    key: &str,
) -> Result<Option<T>, NodError> {
    let txn = db
        .begin_read()
        .map_err(|error| index_error("cannot start read transaction", error))?;
    let table = txn
        .open_table(table_def)
        .map_err(|error| index_error("cannot open index table", error))?;
    match table
        .get(key)
        .map_err(|error| index_error("cannot read index entry", error))?
    {
        Some(value) => Ok(Some(decode::<T>(value.value())?)),
        None => Ok(None),
    }
}

fn keys_with_prefix(
    table: &redb::Table<'_, &str, &[u8]>,
    key_prefix: &str,
) -> Result<Vec<String>, NodError> {
    let mut keys = Vec::new();
    for entry in table
        .iter()
        .map_err(|error| index_error("cannot iterate index table", error))?
    {
        let (key, _) = entry.map_err(|error| index_error("cannot read index entry", error))?;
        if key.value().starts_with(key_prefix) {
            keys.push(key.value().to_string());
        }
    }
    Ok(keys)
}

/// Redb-backed metadata index.
pub struct RedbCacheIndex {
    db: Arc<Database>,
    path: PathBuf,
}

impl std::fmt::Debug for RedbCacheIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedbCacheIndex")
            .field("path", &self.path)
            .finish()
    }
}

impl RedbCacheIndex {
    /// Opens or creates the index at `path`, verifying the schema version.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, NodError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            crate::state::shared::ensure_shared_dir(parent)
                .map_err(|error| index_error("cannot create index directory", error))?;
        }
        let db =
            Database::create(&path).map_err(|error| index_error("cannot open index", error))?;
        let index = Self {
            db: Arc::new(db),
            path,
        };
        index.initialize()?;
        index.enforce_file_mode()?;
        Ok(index)
    }

    /// Recreates a corrupt/lost index file (used by rebuild workflows).
    pub fn recreate(path: impl Into<PathBuf>) -> Result<Self, NodError> {
        let path = path.into();
        if path.exists() {
            std::fs::remove_file(&path).map_err(|error| {
                index_error(
                    &format!("cannot remove index {} for rebuild", path.display()),
                    error,
                )
            })?;
        }
        Self::open(path)
    }

    fn enforce_file_mode(&self) -> Result<(), NodError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o660))
                .map_err(|error| index_error("cannot set index permissions", error))?;
        }
        Ok(())
    }

    fn initialize(&self) -> Result<(), NodError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start index init transaction", error))?;
        {
            let mut meta = txn
                .open_table(TABLE_META)
                .map_err(|error| index_error("cannot open meta table", error))?;
            let existing = meta
                .get("schema_version")
                .map_err(|error| index_error("cannot read schema version", error))?
                .map(|guard| guard.value().to_vec());
            match existing {
                Some(bytes) => {
                    let version: u32 = decode(&bytes)?;
                    if version != CACHE_INDEX_SCHEMA_VERSION {
                        return Err(NodError::artifact(
                            "cache.index_version",
                            format!(
                                "cache index schema version {version} is unsupported (expected {}); rebuild the index",
                                CACHE_INDEX_SCHEMA_VERSION
                            ),
                        ));
                    }
                }
                None => {
                    let version = encode(&CACHE_INDEX_SCHEMA_VERSION)?;
                    meta.insert("schema_version", version.as_slice())
                        .map_err(|error| index_error("cannot write schema version", error))?;
                }
            }
        }
        for table in ALL_TABLES {
            let _ = table;
        }
        // Ensure every table exists by opening it once.
        {
            let _ = txn
                .open_table(TABLE_NAMESPACES)
                .map_err(|error| index_error("cannot create namespaces table", error))?;
            let _ = txn
                .open_table(TABLE_MANIFESTS)
                .map_err(|error| index_error("cannot create manifests table", error))?;
            let _ = txn
                .open_table(TABLE_CHUNKS)
                .map_err(|error| index_error("cannot create chunks table", error))?;
            let _ = txn
                .open_table(TABLE_VARIANTS)
                .map_err(|error| index_error("cannot create variants table", error))?;
            let _ = txn
                .open_table(TABLE_VARIANT_URLS)
                .map_err(|error| index_error("cannot create variant_urls table", error))?;
            let _ = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot create uploads table", error))?;
            let _ = txn
                .open_table(TABLE_PINS)
                .map_err(|error| index_error("cannot create pins table", error))?;
            let _ = txn
                .open_table(TABLE_CONFLICTS)
                .map_err(|error| index_error("cannot create conflicts table", error))?;
            let _ = txn
                .open_table(TABLE_TOMBSTONES)
                .map_err(|error| index_error("cannot create tombstones table", error))?;
            let _ = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot create metrics table", error))?;
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit index init transaction", error))
    }

    /// Path of the redb file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn get_namespace_in(
        table: &redb::Table<'_, &str, &[u8]>,
        namespace: &CacheNamespace,
    ) -> Result<Option<CacheNamespaceRecord>, NodError> {
        match table
            .get(namespace.as_str())
            .map_err(|error| index_error("cannot read namespace", error))?
        {
            Some(value) => Ok(Some(decode::<CacheNamespaceRecord>(value.value())?)),
            None => Ok(None),
        }
    }

    fn list_table<T: DeserializeOwned>(
        txn: &redb::ReadTransaction,
        table_def: TableDefinition<&str, &[u8]>,
        key_prefix: Option<&str>,
    ) -> Result<Vec<T>, NodError> {
        let table = txn
            .open_table(table_def)
            .map_err(|error| index_error("cannot open index table", error))?;
        let mut out = Vec::new();
        for entry in table
            .iter()
            .map_err(|error| index_error("cannot iterate index table", error))?
        {
            let (key, value) =
                entry.map_err(|error| index_error("cannot read index entry", error))?;
            if let Some(prefix) = key_prefix {
                if !key.value().starts_with(prefix) {
                    continue;
                }
            }
            out.push(decode::<T>(value.value())?);
        }
        Ok(out)
    }

    fn compute_metrics_in(
        txn: &redb::ReadTransaction,
        namespace: &CacheNamespace,
    ) -> Result<CacheMetrics, NodError> {
        let manifests: Vec<StoredManifestEntry> =
            Self::list_table(txn, TABLE_MANIFESTS, Some(&prefix(namespace)))?;
        let chunks: Vec<ChunkRecord> =
            Self::list_table(txn, TABLE_CHUNKS, Some(&prefix(namespace)))?;
        let variants: Vec<NarVariant> =
            Self::list_table(txn, TABLE_VARIANTS, Some(&prefix(namespace)))?;
        let pins: Vec<CachePin> = Self::list_table(txn, TABLE_PINS, Some(&prefix(namespace)))?;
        let mut metrics = {
            let table = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot open metrics table", error))?;
            match table
                .get(namespace.as_str())
                .map_err(|error| index_error("cannot read metrics", error))?
            {
                Some(value) => decode::<CacheMetrics>(value.value())?,
                None => CacheMetrics::default(),
            }
        };
        metrics.manifests = manifests.len() as u64;
        metrics.chunks = chunks.len() as u64;
        metrics.variants = variants.len() as u64;
        metrics.pins = pins.len() as u64;
        let manifest_bytes: u64 = manifests
            .iter()
            .map(|entry| entry.manifest_bytes)
            .fold(0u64, u64::saturating_add);
        let chunk_bytes: u64 = chunks
            .iter()
            .map(ChunkRecord::stored_bytes)
            .fold(0u64, u64::saturating_add);
        let variant_bytes: u64 = variants
            .iter()
            .map(|variant| variant.file_size)
            .fold(0u64, u64::saturating_add);
        metrics.used_bytes = manifest_bytes
            .saturating_add(chunk_bytes)
            .saturating_add(variant_bytes);
        Ok(metrics)
    }

    fn insert_metrics_additive(
        table: &mut redb::Table<'_, &str, &[u8]>,
        namespace: &CacheNamespace,
        delta: &CacheMetrics,
    ) -> Result<(), NodError> {
        let mut current = match table
            .get(namespace.as_str())
            .map_err(|error| index_error("cannot read metrics", error))?
        {
            Some(value) => decode::<CacheMetrics>(value.value())?,
            None => CacheMetrics::default(),
        };
        current.requests = current.requests.saturating_add(delta.requests);
        current.bytes_uploaded = current.bytes_uploaded.saturating_add(delta.bytes_uploaded);
        current.bytes_served = current.bytes_served.saturating_add(delta.bytes_served);
        current.bytes_deduplicated = current
            .bytes_deduplicated
            .saturating_add(delta.bytes_deduplicated);
        current.chunks_written = current.chunks_written.saturating_add(delta.chunks_written);
        current.chunks_deduplicated = current
            .chunks_deduplicated
            .saturating_add(delta.chunks_deduplicated);
        current.gc_runs = current.gc_runs.saturating_add(delta.gc_runs);
        current.bytes_reclaimed = current
            .bytes_reclaimed
            .saturating_add(delta.bytes_reclaimed);
        current.conflicts = current.conflicts.saturating_add(delta.conflicts);
        current.verify_failures = current
            .verify_failures
            .saturating_add(delta.verify_failures);
        current.scrub_runs = current.scrub_runs.saturating_add(delta.scrub_runs);
        current.scrub_issues = current.scrub_issues.saturating_add(delta.scrub_issues);
        current.scrub_repairs = current.scrub_repairs.saturating_add(delta.scrub_repairs);
        current.scrub_quarantined = current
            .scrub_quarantined
            .saturating_add(delta.scrub_quarantined);
        current.peer.merge(&delta.peer);
        current.build_through.merge(&delta.build_through);
        let bytes = encode(&current)?;
        table
            .insert(namespace.as_str(), bytes.as_slice())
            .map_err(|error| index_error("cannot write metrics", error))?;
        Ok(())
    }

    fn physical_encoding_used_elsewhere(
        chunks_table: &redb::Table<'_, &str, &[u8]>,
        namespace: &CacheNamespace,
        removed_content: &BTreeSet<String>,
        encoded_hash: &ArtifactHash,
    ) -> Result<bool, NodError> {
        let ns_prefix = prefix(namespace);
        for entry in chunks_table
            .iter()
            .map_err(|error| index_error("cannot scan chunks", error))?
        {
            let (key, value) =
                entry.map_err(|error| index_error("cannot read chunk record", error))?;
            let key = key.value();
            if key.starts_with(&ns_prefix) {
                let content = key.strip_prefix(&ns_prefix).unwrap_or_default().to_string();
                if removed_content.contains(&content) {
                    continue;
                }
            }
            let record: ChunkRecord = decode(value.value())?;
            if record
                .encodings
                .iter()
                .any(|encoding| &encoding.encoded_hash == encoded_hash)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[async_trait]
impl CacheIndexPort for RedbCacheIndex {
    async fn get_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Option<CacheNamespaceRecord>, NodError> {
        get_one(&self.db, TABLE_NAMESPACES, namespace.as_str())
    }

    async fn upsert_namespace(&self, record: &CacheNamespaceRecord) -> Result<(), NodError> {
        record.validate()?;
        let bytes = encode(record)?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start namespace transaction", error))?;
        {
            let mut table = txn
                .open_table(TABLE_NAMESPACES)
                .map_err(|error| index_error("cannot open namespaces table", error))?;
            table
                .insert(record.namespace.as_str(), bytes.as_slice())
                .map_err(|error| index_error("cannot write namespace", error))?;
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit namespace", error))
    }

    async fn list_namespaces(&self) -> Result<Vec<CacheNamespaceRecord>, NodError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|error| index_error("cannot start read transaction", error))?;
        Self::list_table(&txn, TABLE_NAMESPACES, None)
    }

    async fn get_store_path(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError> {
        get_one(&self.db, TABLE_MANIFESTS, &key2(namespace, store_path))
    }

    async fn get_store_path_by_hash(
        &self,
        namespace: &CacheNamespace,
        store_path_hash: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError> {
        let entries: Vec<StoredManifestEntry> =
            list_values(&self.db, TABLE_MANIFESTS, Some(&prefix(namespace)))?;
        Ok(entries.into_iter().find(|entry| {
            nod_domain::cache::store_path_hash(&entry.manifest.store_path)
                .map(|hash| hash == store_path_hash)
                .unwrap_or(false)
        }))
    }

    async fn list_manifests(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<StoredManifestEntry>, NodError> {
        list_values(&self.db, TABLE_MANIFESTS, Some(&prefix(namespace)))
    }

    async fn commit_upload(
        &self,
        commit: CacheUploadCommit,
    ) -> Result<CacheCommitOutcome, NodError> {
        let namespace = commit.namespace.clone();
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start upload transaction", error))?;
        let result = (|| -> Result<CacheCommitOutcome, NodError> {
            let namespaces = txn
                .open_table(TABLE_NAMESPACES)
                .map_err(|error| index_error("cannot open namespaces table", error))?;
            let record = Self::get_namespace_in(&namespaces, &namespace)?.ok_or_else(|| {
                NodError::artifact(
                    "cache.namespace",
                    format!("cache namespace `{namespace}` is not configured"),
                )
            })?;
            let mut manifests = txn
                .open_table(TABLE_MANIFESTS)
                .map_err(|error| index_error("cannot open manifests table", error))?;
            let mut uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let mut chunks = txn
                .open_table(TABLE_CHUNKS)
                .map_err(|error| index_error("cannot open chunks table", error))?;
            let mut conflicts = txn
                .open_table(TABLE_CONFLICTS)
                .map_err(|error| index_error("cannot open conflicts table", error))?;
            let mut metrics_table = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot open metrics table", error))?;
            if let Some(txn_id) = commit.transaction_id {
                let upload_key = key2(&namespace, &txn_id.to_string());
                let upload: Option<UploadTransaction> = match uploads
                    .get(upload_key.as_str())
                    .map_err(|error| index_error("cannot read upload transaction", error))?
                {
                    Some(value) => Some(decode(value.value())?),
                    None => None,
                };
                let Some(upload) = upload else {
                    return Err(NodError::artifact(
                        "cache.upload_txn",
                        "upload transaction is missing",
                    ));
                };
                if upload.namespace != namespace || upload.store_path != commit.manifest.store_path
                {
                    return Err(NodError::artifact(
                        "cache.upload_txn",
                        "upload transaction does not match manifest path/namespace",
                    ));
                }
                if upload.is_expired(commit.at) {
                    uploads
                        .remove(upload_key.as_str())
                        .map_err(|error| index_error("cannot remove expired upload", error))?;
                    return Err(NodError::artifact(
                        "cache.upload_expired",
                        "upload transaction expired",
                    ));
                }
            }
            let manifest_key = key2(&namespace, &commit.manifest.store_path);
            let existing: Option<StoredManifestEntry> = match manifests
                .get(manifest_key.as_str())
                .map_err(|error| {
                index_error("cannot read store path mapping", error)
            })? {
                Some(value) => Some(decode(value.value())?),
                None => None,
            };
            if let Some(existing) = &existing {
                if existing.manifest.nar_hash == commit.manifest.nar_hash {
                    if let Some(txn_id) = commit.transaction_id {
                        let _ = uploads.remove(key2(&namespace, &txn_id.to_string()).as_str());
                    }
                    let mut delta = CacheMetrics {
                        requests: 1,
                        bytes_deduplicated: commit.manifest.nar_size,
                        ..Default::default()
                    };
                    delta.chunks_deduplicated = commit.manifest.chunks.len() as u64;
                    Self::insert_metrics_additive(&mut metrics_table, &namespace, &delta)?;
                    return Ok(CacheCommitOutcome {
                        status: CacheCommitStatus::Idempotent,
                        entry: Some(existing.clone()),
                        conflict: None,
                        manifest_bytes: 0,
                        bytes_stored: 0,
                        bytes_deduplicated: commit.manifest.nar_size,
                        chunks_written: 0,
                        chunks_deduplicated: commit.manifest.chunks.len() as u64,
                    });
                }
                let allow_ca_replace = record.trust.conflict_policy
                    == ConflictPolicy::AllowContentAddressed
                    && commit.manifest.ca.is_some();
                if !allow_ca_replace {
                    let conflict = CacheConflictRecord {
                        id: uuid::Uuid::new_v4(),
                        namespace: namespace.clone(),
                        store_path: commit.manifest.store_path.clone(),
                        existing_nar_hash: existing.manifest.nar_hash,
                        incoming_nar_hash: commit.manifest.nar_hash,
                        existing_manifest_hash: existing.manifest_hash,
                        incoming_manifest_hash: Some(commit.manifest_hash),
                        quarantined: commit.quarantine_conflict,
                        actor: commit.actor.clone(),
                        correlation_id: commit.correlation_id.clone(),
                        recorded_at: commit.at,
                    };
                    conflict.validate()?;
                    let conflict_key = key2(&namespace, &conflict.id.to_string());
                    let bytes = encode(&conflict)?;
                    conflicts
                        .insert(conflict_key.as_str(), bytes.as_slice())
                        .map_err(|error| index_error("cannot write conflict record", error))?;
                    if let Some(txn_id) = commit.transaction_id {
                        let _ = uploads.remove(key2(&namespace, &txn_id.to_string()).as_str());
                    }
                    Self::insert_metrics_additive(
                        &mut metrics_table,
                        &namespace,
                        &CacheMetrics {
                            requests: 1,
                            conflicts: 1,
                            bytes_deduplicated: commit.manifest.nar_size,
                            ..Default::default()
                        },
                    )?;
                    return Ok(CacheCommitOutcome {
                        status: CacheCommitStatus::Conflict,
                        entry: None,
                        conflict: Some(conflict),
                        manifest_bytes: 0,
                        bytes_stored: 0,
                        bytes_deduplicated: commit.manifest.nar_size,
                        chunks_written: 0,
                        chunks_deduplicated: 0,
                    });
                }
            }
            // Compute chunk metadata and new bytes before quota check.
            let mut new_encoded_bytes = 0u64;
            let mut new_chunk_count = 0u64;
            let mut dedup_chunk_count = 0u64;
            let mut dedup_encoded_bytes = 0u64;
            let mut merged_records: Vec<(String, ChunkRecord)> = Vec::new();
            for chunk in &commit.chunks {
                chunk.validate()?;
                let chunk_key = key2(&namespace, &chunk.content_hash.to_hex());
                let existing_chunk: Option<ChunkRecord> = match chunks
                    .get(chunk_key.as_str())
                    .map_err(|error| index_error("cannot read chunk metadata", error))?
                {
                    Some(value) => Some(decode(value.value())?),
                    None => None,
                };
                let mut merged = existing_chunk.clone().unwrap_or_else(|| ChunkRecord {
                    content_hash: chunk.content_hash,
                    raw_len: chunk.raw_len,
                    encodings: Vec::new(),
                });
                if existing_chunk.is_none() {
                    new_chunk_count += 1;
                } else {
                    dedup_chunk_count += 1;
                }
                for encoding in &chunk.encodings {
                    encoding.validate(chunk.raw_len)?;
                    let exists = merged
                        .encodings
                        .iter()
                        .any(|item| item.encoded_hash == encoding.encoded_hash);
                    if !exists {
                        new_encoded_bytes = new_encoded_bytes.saturating_add(encoding.encoded_len);
                        merged.encodings.push(encoding.clone());
                    } else {
                        dedup_encoded_bytes =
                            dedup_encoded_bytes.saturating_add(encoding.encoded_len);
                    }
                }
                merged.validate()?;
                merged_records.push((chunk_key, merged));
            }
            // Quota check inside the transaction using current tables.
            let mut manifest_count = 0u64;
            let mut manifest_bytes_total = 0u64;
            let ns_prefix = prefix(&namespace);
            for entry in manifests
                .iter()
                .map_err(|error| index_error("cannot scan manifests", error))?
            {
                let (entry_key, entry_value) =
                    entry.map_err(|error| index_error("cannot read manifest", error))?;
                if entry_key.value().starts_with(&ns_prefix) {
                    let entry: StoredManifestEntry = decode(entry_value.value())?;
                    manifest_count += 1;
                    manifest_bytes_total =
                        manifest_bytes_total.saturating_add(entry.manifest_bytes);
                }
            }
            let mut chunk_count = 0u64;
            let mut chunk_bytes_total = 0u64;
            for entry in chunks
                .iter()
                .map_err(|error| index_error("cannot scan chunks", error))?
            {
                let (entry_key, entry_value) =
                    entry.map_err(|error| index_error("cannot read chunk", error))?;
                if entry_key.value().starts_with(&ns_prefix) {
                    let record: ChunkRecord = decode(entry_value.value())?;
                    chunk_count += 1;
                    chunk_bytes_total = chunk_bytes_total.saturating_add(record.stored_bytes());
                }
            }
            let mut variant_bytes_total = 0u64;
            {
                let variants = txn
                    .open_table(TABLE_VARIANTS)
                    .map_err(|error| index_error("cannot open variants table", error))?;
                for entry in variants
                    .iter()
                    .map_err(|error| index_error("cannot scan variants", error))?
                {
                    let (entry_key, entry_value) =
                        entry.map_err(|error| index_error("cannot read variant", error))?;
                    if entry_key.value().starts_with(&ns_prefix) {
                        let variant: NarVariant = decode(entry_value.value())?;
                        variant_bytes_total = variant_bytes_total.saturating_add(variant.file_size);
                    }
                }
            }
            let used_bytes = manifest_bytes_total
                .saturating_add(chunk_bytes_total)
                .saturating_add(variant_bytes_total);
            let additional_bytes = commit.manifest_bytes.saturating_add(new_encoded_bytes);
            record.quota.check_bytes(used_bytes, additional_bytes)?;
            if existing.is_none() && manifest_count >= record.quota.max_manifests {
                return Err(ArtifactError::LimitExceeded(format!(
                    "cache manifest quota exceeded ({} > {})",
                    manifest_count.saturating_add(1),
                    record.quota.max_manifests
                ))
                .into());
            }
            if chunk_count.saturating_add(new_chunk_count) > record.quota.max_chunks {
                return Err(
                    ArtifactError::LimitExceeded("cache chunk quota exceeded".into()).into(),
                );
            }
            for (chunk_key, merged) in &merged_records {
                let bytes = encode(merged)?;
                chunks
                    .insert(chunk_key.as_str(), bytes.as_slice())
                    .map_err(|error| index_error("cannot write chunk metadata", error))?;
            }
            let entry = StoredManifestEntry {
                manifest: commit.manifest.clone(),
                manifest_hash: commit.manifest_hash,
                manifest_bytes: commit.manifest_bytes,
                committed_at: commit.at,
            };
            let entry_bytes = encode(&entry)?;
            manifests
                .insert(manifest_key.as_str(), entry_bytes.as_slice())
                .map_err(|error| index_error("cannot write manifest mapping", error))?;
            if let Some(txn_id) = commit.transaction_id {
                let _ = uploads.remove(key2(&namespace, &txn_id.to_string()).as_str());
            }
            Self::insert_metrics_additive(&mut metrics_table, &namespace, &commit.metrics_delta)?;
            Ok(CacheCommitOutcome {
                status: CacheCommitStatus::Committed,
                entry: Some(entry),
                conflict: None,
                manifest_bytes: commit.manifest_bytes,
                bytes_stored: new_encoded_bytes,
                bytes_deduplicated: dedup_encoded_bytes,
                chunks_written: new_chunk_count,
                chunks_deduplicated: dedup_chunk_count,
            })
        })();
        match result {
            Ok(outcome) => {
                txn.commit()
                    .map_err(|error| index_error("cannot commit upload transaction", error))?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    async fn record_conflict(&self, record: &CacheConflictRecord) -> Result<(), NodError> {
        record.validate()?;
        let bytes = encode(record)?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start conflict transaction", error))?;
        {
            let mut table = txn
                .open_table(TABLE_CONFLICTS)
                .map_err(|error| index_error("cannot open conflicts table", error))?;
            table
                .insert(
                    key2(&record.namespace, &record.id.to_string()).as_str(),
                    bytes.as_slice(),
                )
                .map_err(|error| index_error("cannot write conflict record", error))?;
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit conflict record", error))
    }

    async fn list_conflicts(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<CacheConflictRecord>, NodError> {
        list_values(&self.db, TABLE_CONFLICTS, Some(&prefix(namespace)))
    }

    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        content_hash: &ArtifactHash,
    ) -> Result<Option<ChunkRecord>, NodError> {
        get_one(
            &self.db,
            TABLE_CHUNKS,
            &key2(namespace, &content_hash.to_hex()),
        )
    }

    async fn list_chunks(&self, namespace: &CacheNamespace) -> Result<Vec<ChunkRecord>, NodError> {
        list_values(&self.db, TABLE_CHUNKS, Some(&prefix(namespace)))
    }

    async fn get_variant(
        &self,
        namespace: &CacheNamespace,
        nar_hash: &NixSha256,
        compression: CacheCompression,
        level: Option<i32>,
    ) -> Result<Option<NarVariant>, NodError> {
        get_one(
            &self.db,
            TABLE_VARIANTS,
            &variant_key(namespace, nar_hash, compression, level),
        )
    }

    async fn get_variant_by_url(
        &self,
        namespace: &CacheNamespace,
        url: &str,
    ) -> Result<Option<NarVariant>, NodError> {
        let Some(key) = get_one::<String>(&self.db, TABLE_VARIANT_URLS, &key2(namespace, url))?
        else {
            return Ok(None);
        };
        get_one(&self.db, TABLE_VARIANTS, &key)
    }

    async fn list_variants(&self, namespace: &CacheNamespace) -> Result<Vec<NarVariant>, NodError> {
        list_values(&self.db, TABLE_VARIANTS, Some(&prefix(namespace)))
    }

    async fn remove_variant(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> Result<bool, NodError> {
        let key = variant_key(
            namespace,
            &variant.nar_hash,
            variant.compression,
            variant.level,
        );
        let url_key = key2(namespace, &variant.url);
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start variant removal transaction", error))?;
        let removed = {
            let mut variants = txn
                .open_table(TABLE_VARIANTS)
                .map_err(|error| index_error("cannot open variants table", error))?;
            let mut urls = txn
                .open_table(TABLE_VARIANT_URLS)
                .map_err(|error| index_error("cannot open variant URLs table", error))?;
            let removed = variants
                .remove(key.as_str())
                .map_err(|error| index_error("cannot remove variant", error))?
                .is_some();
            let _ = urls.remove(url_key.as_str());
            removed
        };
        txn.commit()
            .map_err(|error| index_error("cannot commit variant removal", error))?;
        Ok(removed)
    }

    async fn put_variant(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
        metrics_delta: &CacheMetrics,
    ) -> Result<(), NodError> {
        let key = variant_key(
            namespace,
            &variant.nar_hash,
            variant.compression,
            variant.level,
        );
        let bytes = encode(variant)?;
        let url_key = key2(namespace, &variant.url);
        let key_bytes = encode(&key)?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start variant transaction", error))?;
        {
            let mut variants = txn
                .open_table(TABLE_VARIANTS)
                .map_err(|error| index_error("cannot open variants table", error))?;
            let mut urls = txn
                .open_table(TABLE_VARIANT_URLS)
                .map_err(|error| index_error("cannot open variant URLs table", error))?;
            let mut metrics = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot open metrics table", error))?;
            variants
                .insert(key.as_str(), bytes.as_slice())
                .map_err(|error| index_error("cannot write variant", error))?;
            urls.insert(url_key.as_str(), key_bytes.as_slice())
                .map_err(|error| index_error("cannot write variant URL", error))?;
            if metrics_delta.requests != 0
                || metrics_delta.bytes_uploaded != 0
                || metrics_delta.bytes_served != 0
            {
                Self::insert_metrics_additive(&mut metrics, namespace, metrics_delta)?;
            }
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit variant", error))
    }

    async fn create_upload(&self, transaction: &UploadTransaction) -> Result<(), NodError> {
        transaction.validate()?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start upload create transaction", error))?;
        let result = (|| -> Result<(), NodError> {
            let namespaces = txn
                .open_table(TABLE_NAMESPACES)
                .map_err(|error| index_error("cannot open namespaces table", error))?;
            let record =
                Self::get_namespace_in(&namespaces, &transaction.namespace)?.ok_or_else(|| {
                    NodError::artifact(
                        "cache.namespace",
                        format!(
                            "cache namespace `{}` is not configured",
                            transaction.namespace
                        ),
                    )
                })?;
            let mut uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let key = key2(&transaction.namespace, &transaction.id.to_string());
            if uploads
                .get(key.as_str())
                .map_err(|error| index_error("cannot read upload", error))?
                .is_some()
            {
                return Err(NodError::artifact(
                    "cache.upload_txn",
                    "upload transaction id already exists",
                ));
            }
            let mut reserved = 0u64;
            for entry in uploads
                .iter()
                .map_err(|error| index_error("cannot scan uploads", error))?
            {
                let (entry_key, value) =
                    entry.map_err(|error| index_error("cannot read upload", error))?;
                if !entry_key
                    .value()
                    .starts_with(&prefix(&transaction.namespace))
                {
                    continue;
                }
                let upload: UploadTransaction = decode(value.value())?;
                if !upload.is_expired(transaction.created_at) && upload.state != UploadState::Failed
                {
                    reserved = reserved.saturating_add(upload.reserved_bytes);
                }
            }
            let ns_prefix = prefix(&transaction.namespace);
            let mut used_bytes = 0u64;
            {
                let manifests = txn
                    .open_table(TABLE_MANIFESTS)
                    .map_err(|error| index_error("cannot open manifests table", error))?;
                for entry in manifests
                    .iter()
                    .map_err(|error| index_error("cannot scan manifests", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read manifest", error))?;
                    if key.value().starts_with(&ns_prefix) {
                        let entry: StoredManifestEntry = decode(value.value())?;
                        used_bytes = used_bytes.saturating_add(entry.manifest_bytes);
                    }
                }
            }
            {
                let chunks = txn
                    .open_table(TABLE_CHUNKS)
                    .map_err(|error| index_error("cannot open chunks table", error))?;
                for entry in chunks
                    .iter()
                    .map_err(|error| index_error("cannot scan chunks", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read chunk", error))?;
                    if key.value().starts_with(&ns_prefix) {
                        let record: ChunkRecord = decode(value.value())?;
                        used_bytes = used_bytes.saturating_add(record.stored_bytes());
                    }
                }
            }
            {
                let variants = txn
                    .open_table(TABLE_VARIANTS)
                    .map_err(|error| index_error("cannot open variants table", error))?;
                for entry in variants
                    .iter()
                    .map_err(|error| index_error("cannot scan variants", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read variant", error))?;
                    if key.value().starts_with(&ns_prefix) {
                        let variant: NarVariant = decode(value.value())?;
                        used_bytes = used_bytes.saturating_add(variant.file_size);
                    }
                }
            }
            record.quota.check_bytes(
                used_bytes.saturating_add(reserved),
                transaction.reserved_bytes,
            )?;
            let bytes = encode(transaction)?;
            uploads
                .insert(key.as_str(), bytes.as_slice())
                .map_err(|error| index_error("cannot write upload transaction", error))?;
            Ok(())
        })();
        match result {
            Ok(()) => txn
                .commit()
                .map_err(|error| index_error("cannot commit upload create", error)),
            Err(error) => Err(error),
        }
    }

    async fn update_upload(&self, transaction: &UploadTransaction) -> Result<(), NodError> {
        transaction.validate()?;
        let bytes = encode(transaction)?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start upload update transaction", error))?;
        let result = (|| -> Result<(), NodError> {
            let mut uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let key = key2(&transaction.namespace, &transaction.id.to_string());
            if uploads
                .get(key.as_str())
                .map_err(|error| index_error("cannot read upload", error))?
                .is_none()
            {
                return Err(NodError::artifact(
                    "cache.upload_txn",
                    "upload transaction is missing",
                ));
            }
            uploads
                .insert(key.as_str(), bytes.as_slice())
                .map_err(|error| index_error("cannot update upload", error))?;
            Ok(())
        })();
        match result {
            Ok(()) => txn
                .commit()
                .map_err(|error| index_error("cannot commit upload update", error)),
            Err(error) => Err(error),
        }
    }

    async fn get_upload(
        &self,
        namespace: &CacheNamespace,
        id: uuid::Uuid,
    ) -> Result<Option<UploadTransaction>, NodError> {
        get_one(&self.db, TABLE_UPLOADS, &key2(namespace, &id.to_string()))
    }

    async fn list_uploads(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<UploadTransaction>, NodError> {
        list_values(&self.db, TABLE_UPLOADS, Some(&prefix(namespace)))
    }

    async fn remove_upload(
        &self,
        namespace: &CacheNamespace,
        id: uuid::Uuid,
    ) -> Result<Option<UploadTransaction>, NodError> {
        let existing = self.get_upload(namespace, id).await?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start upload removal", error))?;
        {
            let mut uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let _ = uploads.remove(key2(namespace, &id.to_string()).as_str());
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit upload removal", error))?;
        Ok(existing)
    }

    async fn cleanup_expired_uploads(
        &self,
        now: Timestamp,
    ) -> Result<Vec<UploadTransaction>, NodError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start upload cleanup", error))?;
        let expired = {
            let mut uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let mut expired = Vec::new();
            let mut keys = Vec::new();
            for entry in uploads
                .iter()
                .map_err(|error| index_error("cannot scan uploads", error))?
            {
                let (key, value) =
                    entry.map_err(|error| index_error("cannot read upload", error))?;
                let upload: UploadTransaction = decode(value.value())?;
                if upload.is_expired(now)
                    || matches!(upload.state, UploadState::Failed | UploadState::Committed)
                {
                    expired.push(upload);
                    keys.push(key.value().to_string());
                }
            }
            for key in keys {
                let _ = uploads.remove(key.as_str());
            }
            expired
        };
        txn.commit()
            .map_err(|error| index_error("cannot commit upload cleanup", error))?;
        Ok(expired)
    }

    async fn create_pin(&self, pin: &CachePin) -> Result<(), NodError> {
        pin.validate()?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start pin transaction", error))?;
        let result = (|| -> Result<(), NodError> {
            let namespaces = txn
                .open_table(TABLE_NAMESPACES)
                .map_err(|error| index_error("cannot open namespaces table", error))?;
            let record = Self::get_namespace_in(&namespaces, &pin.namespace)?.ok_or_else(|| {
                NodError::artifact(
                    "cache.namespace",
                    format!("cache namespace `{}` is not configured", pin.namespace),
                )
            })?;
            let mut pins = txn
                .open_table(TABLE_PINS)
                .map_err(|error| index_error("cannot open pins table", error))?;
            let mut active = 0u64;
            for entry in pins
                .iter()
                .map_err(|error| index_error("cannot scan pins", error))?
            {
                let (key, value) = entry.map_err(|error| index_error("cannot read pin", error))?;
                if !key.value().starts_with(&prefix(&pin.namespace)) {
                    continue;
                }
                let existing: CachePin = decode(value.value())?;
                if !existing.is_expired(pin.created_at) {
                    active = active.saturating_add(1);
                }
            }
            if active >= record.quota.max_pins {
                return Err(ArtifactError::LimitExceeded("cache pin quota exceeded".into()).into());
            }
            let bytes = encode(pin)?;
            pins.insert(
                key2(&pin.namespace, &pin.id.to_string()).as_str(),
                bytes.as_slice(),
            )
            .map_err(|error| index_error("cannot write pin", error))?;
            Ok(())
        })();
        match result {
            Ok(()) => txn
                .commit()
                .map_err(|error| index_error("cannot commit pin", error)),
            Err(error) => Err(error),
        }
    }

    async fn list_pins(&self, namespace: &CacheNamespace) -> Result<Vec<CachePin>, NodError> {
        list_values(&self.db, TABLE_PINS, Some(&prefix(namespace)))
    }

    async fn delete_pin(
        &self,
        namespace: &CacheNamespace,
        id: uuid::Uuid,
    ) -> Result<Option<CachePin>, NodError> {
        let existing: Option<CachePin> =
            get_one(&self.db, TABLE_PINS, &key2(namespace, &id.to_string()))?;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start pin removal", error))?;
        {
            let mut pins = txn
                .open_table(TABLE_PINS)
                .map_err(|error| index_error("cannot open pins table", error))?;
            let _ = pins.remove(key2(namespace, &id.to_string()).as_str());
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit pin removal", error))?;
        Ok(existing)
    }

    async fn commit_gc(
        &self,
        request: CacheGcCommitRequest,
    ) -> Result<CacheGcCommitOutcome, NodError> {
        let namespace = request.namespace.clone();
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start GC transaction", error))?;
        let result = (|| -> Result<CacheGcCommitOutcome, NodError> {
            let mut manifests = txn
                .open_table(TABLE_MANIFESTS)
                .map_err(|error| index_error("cannot open manifests table", error))?;
            let mut chunks = txn
                .open_table(TABLE_CHUNKS)
                .map_err(|error| index_error("cannot open chunks table", error))?;
            let mut variants = txn
                .open_table(TABLE_VARIANTS)
                .map_err(|error| index_error("cannot open variants table", error))?;
            let mut urls = txn
                .open_table(TABLE_VARIANT_URLS)
                .map_err(|error| index_error("cannot open variant URLs table", error))?;
            let pins = txn
                .open_table(TABLE_PINS)
                .map_err(|error| index_error("cannot open pins table", error))?;
            let uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let mut metrics = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot open metrics table", error))?;
            // Re-check active pins and active uploads inside the transaction.
            let mut protected_paths: BTreeSet<String> = BTreeSet::new();
            let mut closure_pinned: BTreeSet<String> = BTreeSet::new();
            for entry in pins
                .iter()
                .map_err(|error| index_error("cannot scan pins", error))?
            {
                let (key, value) = entry.map_err(|error| index_error("cannot read pin", error))?;
                if !key.value().starts_with(&prefix(&namespace)) {
                    continue;
                }
                let pin: CachePin = decode(value.value())?;
                if pin.is_expired(request.at) {
                    continue;
                }
                protected_paths.insert(pin.store_path.clone());
                if pin.closure {
                    closure_pinned.insert(pin.store_path.clone());
                }
            }
            // Expand closure pins over the current manifest graph.
            let all_manifests: Vec<(String, StoredManifestEntry)> = {
                let mut all = Vec::new();
                for entry in manifests
                    .iter()
                    .map_err(|error| index_error("cannot scan manifests", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read manifest", error))?;
                    if key.value().starts_with(&prefix(&namespace)) {
                        all.push((key.value().to_string(), decode(value.value())?));
                    }
                }
                all
            };
            let by_path: BTreeMap<String, StoredManifestEntry> = all_manifests
                .iter()
                .map(|(_, entry)| (entry.manifest.store_path.clone(), entry.clone()))
                .collect();
            let mut queue: Vec<String> = closure_pinned.into_iter().collect();
            while let Some(path) = queue.pop() {
                if !protected_paths.insert(path.clone()) {
                    continue;
                }
                if let Some(entry) = by_path.get(&path) {
                    for reference in &entry.manifest.references {
                        if reference != &path {
                            queue.push(reference.clone());
                        }
                    }
                }
            }
            let mut protected_chunks: BTreeSet<ArtifactHash> = BTreeSet::new();
            for entry in uploads
                .iter()
                .map_err(|error| index_error("cannot scan uploads", error))?
            {
                let (key, value) =
                    entry.map_err(|error| index_error("cannot read upload", error))?;
                if !key.value().starts_with(&prefix(&namespace)) {
                    continue;
                }
                let upload: UploadTransaction = decode(value.value())?;
                if upload.is_expired(request.at) || upload.state == UploadState::Failed {
                    continue;
                }
                for hash in &upload.staged_chunks {
                    protected_chunks.insert(*hash);
                }
            }
            let mut manifest_objects = Vec::new();
            let mut removed_paths = BTreeSet::new();
            let mut manifests_removed = 0u64;
            let mut bytes_reclaimed = 0u64;
            for candidate in &request.plan.manifests {
                if protected_paths.contains(&candidate.store_path) {
                    continue;
                }
                let key = key2(&namespace, &candidate.store_path);
                let entry_opt: Option<StoredManifestEntry> = match manifests
                    .get(key.as_str())
                    .map_err(|error| index_error("cannot read manifest", error))?
                {
                    Some(value) => Some(decode(value.value())?),
                    None => None,
                };
                if let Some(entry) = entry_opt {
                    if entry.manifest_hash != candidate.manifest_hash {
                        continue;
                    }
                    bytes_reclaimed = bytes_reclaimed.saturating_add(entry.manifest_bytes);
                    manifest_objects.push(entry.manifest_hash);
                    manifests
                        .remove(key.as_str())
                        .map_err(|error| index_error("cannot remove manifest", error))?;
                    removed_paths.insert(candidate.store_path.clone());
                    manifests_removed += 1;
                }
            }
            // Remaining manifests define kept chunks.
            let mut kept_chunks: BTreeSet<ArtifactHash> = protected_chunks;
            for entry in manifests
                .iter()
                .map_err(|error| index_error("cannot scan manifests", error))?
            {
                let (key, value) =
                    entry.map_err(|error| index_error("cannot read manifest", error))?;
                if !key.value().starts_with(&prefix(&namespace)) {
                    continue;
                }
                let entry: StoredManifestEntry = decode(value.value())?;
                for chunk in &entry.manifest.chunks {
                    kept_chunks.insert(chunk.content_hash);
                }
            }
            let mut chunks_removed = 0u64;
            let mut physical_encodings = Vec::new();
            let mut removed_content_hex: BTreeSet<String> = BTreeSet::new();
            for candidate in &request.plan.chunks {
                if kept_chunks.contains(&candidate.content_hash) {
                    continue;
                }
                let key = key2(&namespace, &candidate.content_hash.to_hex());
                let record_opt: Option<ChunkRecord> = match chunks
                    .get(key.as_str())
                    .map_err(|error| index_error("cannot read chunk", error))?
                {
                    Some(value) => Some(decode(value.value())?),
                    None => None,
                };
                if let Some(record) = record_opt {
                    let stored = record.stored_bytes();
                    chunks
                        .remove(key.as_str())
                        .map_err(|error| index_error("cannot remove chunk", error))?;
                    removed_content_hex.insert(candidate.content_hash.to_hex());
                    chunks_removed += 1;
                    bytes_reclaimed = bytes_reclaimed.saturating_add(stored);
                    physical_encodings.extend(record.encodings);
                }
            }
            // Filter physical encodings still referenced by other namespaces
            // (shared pool safety).
            let mut removable_encodings = Vec::new();
            for encoding in physical_encodings {
                if !Self::physical_encoding_used_elsewhere(
                    &chunks,
                    &namespace,
                    &removed_content_hex,
                    &encoding.encoded_hash,
                )? {
                    removable_encodings.push(encoding);
                }
            }
            let mut variants_removed = Vec::new();
            let candidate_keys: BTreeSet<String> = request
                .plan
                .variants
                .iter()
                .map(|candidate| candidate.key.clone())
                .collect();
            let variant_entries: Vec<(String, NarVariant)> = {
                let mut out = Vec::new();
                for entry in variants
                    .iter()
                    .map_err(|error| index_error("cannot scan variants", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read variant", error))?;
                    if key.value().starts_with(&prefix(&namespace)) {
                        out.push((key.value().to_string(), decode(value.value())?));
                    }
                }
                out
            };
            for (key, variant) in variant_entries {
                if !candidate_keys.contains(&variant.key()) {
                    continue;
                }
                bytes_reclaimed = bytes_reclaimed.saturating_add(variant.file_size);
                variants
                    .remove(key.as_str())
                    .map_err(|error| index_error("cannot remove variant", error))?;
                let _ = urls.remove(key2(&namespace, &variant.url).as_str());
                variants_removed.push(variant);
            }
            Self::insert_metrics_additive(
                &mut metrics,
                &namespace,
                &CacheMetrics {
                    gc_runs: 1,
                    bytes_reclaimed,
                    ..Default::default()
                },
            )?;
            Ok(CacheGcCommitOutcome {
                manifests_removed,
                chunks_removed,
                variants_removed,
                manifest_objects,
                physical_encodings: removable_encodings,
                bytes_reclaimed,
            })
        })();
        match result {
            Ok(outcome) => {
                txn.commit()
                    .map_err(|error| index_error("cannot commit GC transaction", error))?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    async fn commit_delete(
        &self,
        request: CacheDeleteCommitRequest,
    ) -> Result<CacheDeleteCommitOutcome, NodError> {
        let namespace = request.namespace.clone();
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start delete transaction", error))?;
        let result = (|| -> Result<CacheDeleteCommitOutcome, NodError> {
            let mut namespaces = txn
                .open_table(TABLE_NAMESPACES)
                .map_err(|error| index_error("cannot open namespaces table", error))?;
            if Self::get_namespace_in(&namespaces, &namespace)?.is_none() {
                return Err(NodError::artifact(
                    "cache.namespace",
                    format!("cache namespace `{namespace}` is not configured"),
                ));
            }
            let mut manifests = txn
                .open_table(TABLE_MANIFESTS)
                .map_err(|error| index_error("cannot open manifests table", error))?;
            let mut chunks = txn
                .open_table(TABLE_CHUNKS)
                .map_err(|error| index_error("cannot open chunks table", error))?;
            let mut variants = txn
                .open_table(TABLE_VARIANTS)
                .map_err(|error| index_error("cannot open variants table", error))?;
            let mut urls = txn
                .open_table(TABLE_VARIANT_URLS)
                .map_err(|error| index_error("cannot open variant URLs table", error))?;
            let mut pins = txn
                .open_table(TABLE_PINS)
                .map_err(|error| index_error("cannot open pins table", error))?;
            let mut uploads = txn
                .open_table(TABLE_UPLOADS)
                .map_err(|error| index_error("cannot open uploads table", error))?;
            let mut conflicts = txn
                .open_table(TABLE_CONFLICTS)
                .map_err(|error| index_error("cannot open conflicts table", error))?;
            let mut tombstones = txn
                .open_table(TABLE_TOMBSTONES)
                .map_err(|error| index_error("cannot open tombstones table", error))?;
            let mut metrics = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot open metrics table", error))?;
            let all_manifests: Vec<(String, StoredManifestEntry)> = {
                let mut out = Vec::new();
                for entry in manifests
                    .iter()
                    .map_err(|error| index_error("cannot scan manifests", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read manifest", error))?;
                    if key.value().starts_with(&prefix(&namespace)) {
                        out.push((key.value().to_string(), decode(value.value())?));
                    }
                }
                out
            };
            let target_paths: BTreeSet<String> = if request.delete_namespace {
                all_manifests
                    .iter()
                    .map(|(_, entry)| entry.manifest.store_path.clone())
                    .collect()
            } else {
                request.store_paths.iter().cloned().collect()
            };
            let mut paths_deleted = Vec::new();
            let mut manifest_objects = Vec::new();
            let mut bytes_reclaimed = 0u64;
            let mut removed_nar_hashes: BTreeSet<NixSha256> = BTreeSet::new();
            for (key, entry) in &all_manifests {
                if !target_paths.contains(&entry.manifest.store_path) {
                    continue;
                }
                bytes_reclaimed = bytes_reclaimed.saturating_add(entry.manifest_bytes);
                manifest_objects.push(entry.manifest_hash);
                removed_nar_hashes.insert(entry.manifest.nar_hash);
                paths_deleted.push(entry.manifest.store_path.clone());
                manifests
                    .remove(key.as_str())
                    .map_err(|error| index_error("cannot remove manifest", error))?;
                let pin_keys: Vec<String> = {
                    let mut out = Vec::new();
                    for pin_entry in pins
                        .iter()
                        .map_err(|error| index_error("cannot scan pins", error))?
                    {
                        let (pin_key, pin_value) =
                            pin_entry.map_err(|error| index_error("cannot read pin", error))?;
                        if !pin_key.value().starts_with(&prefix(&namespace)) {
                            continue;
                        }
                        let pin: CachePin = decode(pin_value.value())?;
                        if pin.store_path == entry.manifest.store_path {
                            out.push(pin_key.value().to_string());
                        }
                    }
                    out
                };
                for pin_key in pin_keys {
                    let _ = pins.remove(pin_key.as_str());
                }
            }
            // Determine remaining manifests and chunks.
            let remaining_manifests: Vec<StoredManifestEntry> = {
                let mut out = Vec::new();
                for entry in manifests
                    .iter()
                    .map_err(|error| index_error("cannot scan manifests", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read manifest", error))?;
                    if key.value().starts_with(&prefix(&namespace)) {
                        out.push(decode(value.value())?);
                    }
                }
                out
            };
            let mut kept_chunks: BTreeSet<ArtifactHash> = BTreeSet::new();
            for entry in &remaining_manifests {
                for chunk in &entry.manifest.chunks {
                    kept_chunks.insert(chunk.content_hash);
                }
            }
            if !request.delete_namespace {
                // Keep chunks used by remaining manifests; remove ones only
                // used by deleted paths if we can tell.
                let mut deleted_chunks: BTreeSet<ArtifactHash> = BTreeSet::new();
                for (_, entry) in &all_manifests {
                    if target_paths.contains(&entry.manifest.store_path) {
                        for chunk in &entry.manifest.chunks {
                            deleted_chunks.insert(chunk.content_hash);
                        }
                    }
                }
                for content in deleted_chunks {
                    if kept_chunks.contains(&content) {
                        continue;
                    }
                    let key = key2(&namespace, &content.to_hex());
                    let record_opt: Option<ChunkRecord> = match chunks
                        .get(key.as_str())
                        .map_err(|error| index_error("cannot read chunk", error))?
                    {
                        Some(value) => Some(decode(value.value())?),
                        None => None,
                    };
                    if let Some(record) = record_opt {
                        bytes_reclaimed = bytes_reclaimed.saturating_add(record.stored_bytes());
                    }
                }
            }
            let mut chunks_removed = 0u64;
            let mut physical_encodings = Vec::new();
            let mut removed_content_hex: BTreeSet<String> = BTreeSet::new();
            let chunk_entries: Vec<(String, ChunkRecord)> = {
                let mut out = Vec::new();
                for entry in chunks
                    .iter()
                    .map_err(|error| index_error("cannot scan chunks", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read chunk", error))?;
                    if key.value().starts_with(&prefix(&namespace)) {
                        out.push((key.value().to_string(), decode(value.value())?));
                    }
                }
                out
            };
            for (key, record) in chunk_entries {
                if !request.delete_namespace && kept_chunks.contains(&record.content_hash) {
                    continue;
                }
                let stored = record.stored_bytes();
                chunks
                    .remove(key.as_str())
                    .map_err(|error| index_error("cannot remove chunk", error))?;
                if !request.delete_namespace {
                    bytes_reclaimed = bytes_reclaimed.saturating_add(stored);
                }
                removed_content_hex.insert(record.content_hash.to_hex());
                chunks_removed += 1;
                physical_encodings.extend(record.encodings);
            }
            let mut removable_encodings = Vec::new();
            for encoding in physical_encodings {
                if !Self::physical_encoding_used_elsewhere(
                    &chunks,
                    &namespace,
                    &removed_content_hex,
                    &encoding.encoded_hash,
                )? {
                    removable_encodings.push(encoding);
                }
            }
            let variant_entries: Vec<(String, NarVariant)> = {
                let mut out = Vec::new();
                for entry in variants
                    .iter()
                    .map_err(|error| index_error("cannot scan variants", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| index_error("cannot read variant", error))?;
                    if key.value().starts_with(&prefix(&namespace)) {
                        out.push((key.value().to_string(), decode(value.value())?));
                    }
                }
                out
            };
            let mut variants_removed = Vec::new();
            for (key, variant) in variant_entries {
                if !request.delete_namespace && !removed_nar_hashes.contains(&variant.nar_hash) {
                    continue;
                }
                variants
                    .remove(key.as_str())
                    .map_err(|error| index_error("cannot remove variant", error))?;
                let _ = urls.remove(key2(&namespace, &variant.url).as_str());
                if !request.delete_namespace {
                    bytes_reclaimed = bytes_reclaimed.saturating_add(variant.file_size);
                }
                variants_removed.push(variant);
            }
            if request.delete_namespace {
                let ns_prefix = prefix(&namespace);
                let upload_keys = keys_with_prefix(&uploads, &ns_prefix)?;
                for key in upload_keys {
                    let _ = uploads.remove(key.as_str());
                }
                let pin_keys = keys_with_prefix(&pins, &ns_prefix)?;
                for key in pin_keys {
                    let _ = pins.remove(key.as_str());
                }
                let conflict_keys = keys_with_prefix(&conflicts, &ns_prefix)?;
                for key in conflict_keys {
                    let _ = conflicts.remove(key.as_str());
                }
                let _ = namespaces.remove(namespace.as_str());
                let _ = metrics.remove(namespace.as_str());
            }
            let mut tombstone_ids = Vec::new();
            for tombstone in &request.tombstones {
                tombstone.validate()?;
                let bytes = encode(tombstone)?;
                tombstones
                    .insert(
                        key2(&namespace, &tombstone.id.to_string()).as_str(),
                        bytes.as_slice(),
                    )
                    .map_err(|error| index_error("cannot write tombstone", error))?;
                tombstone_ids.push(tombstone.id);
            }
            if !request.delete_namespace {
                Self::insert_metrics_additive(
                    &mut metrics,
                    &namespace,
                    &CacheMetrics {
                        bytes_reclaimed,
                        ..Default::default()
                    },
                )?;
            }
            Ok(CacheDeleteCommitOutcome {
                namespace_deleted: request.delete_namespace,
                paths_deleted,
                manifests_removed: manifest_objects.len() as u64,
                chunks_removed,
                manifest_objects,
                physical_encodings: removable_encodings,
                variants_removed,
                bytes_reclaimed,
                tombstones: tombstone_ids,
            })
        })();
        match result {
            Ok(outcome) => {
                txn.commit()
                    .map_err(|error| index_error("cannot commit delete transaction", error))?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    async fn list_tombstones(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<CacheTombstone>, NodError> {
        list_values(&self.db, TABLE_TOMBSTONES, Some(&prefix(namespace)))
    }

    async fn rebuild_index(
        &self,
        rebuild: CacheIndexRebuild,
    ) -> Result<CacheIndexRebuildOutcome, NodError> {
        let namespace = rebuild.namespace;
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start rebuild transaction", error))?;
        let result = (|| -> Result<CacheIndexRebuildOutcome, NodError> {
            let mut manifests = txn
                .open_table(TABLE_MANIFESTS)
                .map_err(|error| index_error("cannot open manifests table", error))?;
            let mut chunks = txn
                .open_table(TABLE_CHUNKS)
                .map_err(|error| index_error("cannot open chunks table", error))?;
            let mut variants = txn
                .open_table(TABLE_VARIANTS)
                .map_err(|error| index_error("cannot open variants table", error))?;
            let mut urls = txn
                .open_table(TABLE_VARIANT_URLS)
                .map_err(|error| index_error("cannot open variant URLs table", error))?;
            if rebuild.reset {
                let manifest_keys = keys_with_prefix(&manifests, &prefix(&namespace))?;
                for key in manifest_keys {
                    let _ = manifests.remove(key.as_str());
                }
                let chunk_keys = keys_with_prefix(&chunks, &prefix(&namespace))?;
                for key in chunk_keys {
                    let _ = chunks.remove(key.as_str());
                }
            }
            // Variants are lazily regenerated and not reconstructed from
            // object scans.
            let variant_keys = keys_with_prefix(&variants, &format!("{}\0", namespace.as_str()))?;
            for key in variant_keys {
                let _ = variants.remove(key.as_str());
            }
            let url_keys = keys_with_prefix(&urls, &format!("{}\0", namespace.as_str()))?;
            for key in url_keys {
                let _ = urls.remove(key.as_str());
            }
            let mut manifests_recovered = 0u64;
            for entry in &rebuild.manifests {
                let bytes = encode(entry)?;
                manifests
                    .insert(
                        key2(&namespace, &entry.manifest.store_path).as_str(),
                        bytes.as_slice(),
                    )
                    .map_err(|error| index_error("cannot write rebuilt manifest", error))?;
                manifests_recovered += 1;
            }
            let mut chunks_recovered = 0u64;
            for chunk in &rebuild.chunks {
                let bytes = encode(chunk)?;
                chunks
                    .insert(
                        key2(&namespace, &chunk.content_hash.to_hex()).as_str(),
                        bytes.as_slice(),
                    )
                    .map_err(|error| index_error("cannot write rebuilt chunk", error))?;
                chunks_recovered += 1;
            }
            Ok(CacheIndexRebuildOutcome {
                manifests_recovered,
                chunks_recovered,
            })
        })();
        match result {
            Ok(outcome) => {
                txn.commit()
                    .map_err(|error| index_error("cannot commit rebuild transaction", error))?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    async fn add_metrics(
        &self,
        namespace: &CacheNamespace,
        delta: &CacheMetrics,
    ) -> Result<(), NodError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|error| index_error("cannot start metrics transaction", error))?;
        {
            let mut table = txn
                .open_table(TABLE_METRICS)
                .map_err(|error| index_error("cannot open metrics table", error))?;
            Self::insert_metrics_additive(&mut table, namespace, delta)?;
        }
        txn.commit()
            .map_err(|error| index_error("cannot commit metrics", error))
    }

    async fn metrics(&self, namespace: &CacheNamespace) -> Result<CacheMetrics, NodError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|error| index_error("cannot start metrics read", error))?;
        Self::compute_metrics_in(&txn, namespace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tests_time() -> Timestamp {
        nod_domain::time::from_unix_secs(1_700_000_000)
    }

    #[test]
    fn old_index_schema_and_old_cache_manifest_are_rejected_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("old.redb");
        {
            let db = Database::create(&path).unwrap();
            let table_def: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
            let txn = db.begin_write().unwrap();
            {
                let mut meta = txn.open_table(table_def).unwrap();
                let version = encode(&1u32).unwrap();
                meta.insert("schema_version", version.as_slice()).unwrap();
            }
            txn.commit().unwrap();
        }
        let error = RedbCacheIndex::open(&path).unwrap_err();
        assert!(
            matches!(error, NodError::Artifact { ref code, .. } if code == "cache.index_version"),
            "unexpected error: {error:?}"
        );

        // Fresh indexes use schema v2.
        let fresh = RedbCacheIndex::open(temp.path().join("fresh.redb")).unwrap();
        assert_eq!(
            get_one::<u32>(&fresh.db, TABLE_META, "schema_version").unwrap(),
            Some(CACHE_INDEX_SCHEMA_VERSION)
        );
        assert_eq!(CACHE_INDEX_SCHEMA_VERSION, 2);

        // An old cache manifest carrying namespace/signature field names is
        // rejected by the shared StorePathManifest strict canonical parser.
        let manifest = nod_domain::cache::model::new_cache_manifest(
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            NixSha256::of_bytes(b"nar"),
            3,
            nod_domain::cache::model::ChunkingSpec {
                min: 64,
                avg: 128,
                max: 512,
            },
            vec![nod_domain::cache::model::NarChunk {
                content_hash: ArtifactHash::of_bytes(b"nar"),
                offset: 0,
                raw_len: 3,
            }],
            Vec::new(),
            None,
            None,
            Vec::new(),
            Default::default(),
            None,
            tests_time(),
        );
        let mut legacy = serde_json::to_value(&manifest).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .insert("namespace".into(), serde_json::json!("default"));
        let bytes = serde_json::to_vec(&legacy).unwrap();
        assert!(StorePathManifest::parse_canonical(&bytes, 1024 * 1024).is_err());
    }
}
