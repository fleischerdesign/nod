//! Zero-I/O cache engine: upload state machine, trust/signature
//! orchestration, conflict guard, proof-of-possession policy, closure-aware
//! GC planning, quotas, pin/lease management, verification, export/delete/
//! rebuild and usage/audit/event hooks.
//!
//! Every filesystem, index, codec, signer and Nix interaction goes through the
//! ports in `nod_domain::ports::cache`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Mutex;
use uuid::Uuid;

use nod_domain::actor::Actor;
use nod_domain::artifact::{validate_nix_store_path, ArtifactError, ArtifactHash};
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::cache::config::CacheSigningConfig;
use nod_domain::cache::keys::{
    validate_key_name, CacheKeyRevocation, CacheKeyState, CacheKeysReport, CacheSigningKeyRecord,
    CACHE_KEY_STATE_VERSION,
};
use nod_domain::cache::model::*;
pub use nod_domain::cache::model::{CachePinKind, CachePushOutcome};
use nod_domain::cache::nix::{store_path_hash, NarInfo, NixSha256};
use nod_domain::cache::scrub::{CacheRepairReport, CacheScrubReport};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::cache::{
    CacheNarIngestRequest, CacheNixExportPort, CacheNixSignerPort, CachePorts,
};
use nod_domain::ports::events::EventSink;
use nod_domain::time::Timestamp;

/// Actor/correlation context for cache operations (audit and metering).
#[derive(Debug, Clone, Default)]
pub struct CacheOperationContext {
    /// Authenticated actor, when present.
    pub actor: Option<Actor>,
    /// Correlation id for audit/metering.
    pub correlation_id: Option<String>,
    /// Explicit actor label override (safe identifier, no secrets).
    pub actor_label: Option<String>,
}

impl CacheOperationContext {
    /// System/CLI context with an optional correlation id.
    pub fn system(correlation_id: Option<String>) -> Self {
        Self {
            actor: None,
            correlation_id,
            actor_label: None,
        }
    }

    /// Context from an actor and correlation id.
    pub fn from_actor(actor: Option<Actor>, correlation_id: Option<String>) -> Self {
        Self {
            actor,
            correlation_id,
            actor_label: None,
        }
    }

    /// Safe actor label for pins/conflicts/usage.
    pub fn label(&self) -> Option<String> {
        if let Some(label) = &self.actor_label {
            let sanitized = sanitize_label(label);
            if !sanitized.is_empty() {
                return Some(sanitized);
            }
        }
        self.actor.as_ref().map(|actor| {
            let raw = actor.agent.clone().unwrap_or_else(|| actor.user.clone());
            let sanitized = sanitize_label(&raw);
            if sanitized.is_empty() {
                format!("uid-{}", actor.uid)
            } else {
                sanitized
            }
        })
    }
}

fn sanitize_label(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':') {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    out
}

/// Cache engine options derived from `[cache]` node configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheServiceOptions {
    /// Validation/storage bounds.
    pub limits: CacheLimits,
    /// Versioned FastCDC chunking parameters.
    pub chunking: ChunkingSpec,
    /// At-rest chunk compression codec.
    pub store_compression: CacheCompression,
    /// At-rest zstd level.
    pub store_level: Option<i32>,
    /// Pending upload transaction TTL in seconds.
    pub upload_txn_ttl_secs: u64,
    /// Default GC grace period in seconds.
    pub gc_grace_secs: u64,
}

impl Default for CacheServiceOptions {
    fn default() -> Self {
        Self {
            limits: CacheLimits::default(),
            chunking: ChunkingSpec::default(),
            store_compression: CacheCompression::Zstd,
            store_level: Some(3),
            upload_txn_ttl_secs: 3600,
            gc_grace_secs: 24 * 60 * 60,
        }
    }
}

impl CacheServiceOptions {
    /// Validates the options.
    pub fn validate(&self) -> Result<(), NodError> {
        self.limits.validate()?;
        self.chunking.validate()?;
        if self.chunking.max as u64 > self.limits.max_chunk_bytes {
            return Err(NodError::config(
                "cache chunking max must not exceed cache max_chunk_bytes",
            ));
        }
        if let Some(level) = self.store_level {
            if !(1..=22).contains(&level) {
                return Err(NodError::config("cache store_level must be 1..=22"));
            }
        }
        if self.upload_txn_ttl_secs == 0 {
            return Err(NodError::config(
                "cache upload_txn_ttl_secs must be greater than zero",
            ));
        }
        Ok(())
    }
}

/// Request to push one raw or compressed NAR into the cache.
#[derive(Debug, Clone)]
pub struct CachePushRequest {
    /// Target namespace.
    pub namespace: CacheNamespace,
    /// Full store path.
    pub store_path: String,
    /// Staged source file (raw NAR when source_compression is None, zstd
    /// compressed NAR when Zstd).
    pub nar_path: PathBuf,
    /// Compression of the source file.
    pub source_compression: CacheCompression,
    /// Expected SHA-256 of the source file, when known.
    pub source_file_hash: Option<NixSha256>,
    /// Expected source file size, when known.
    pub source_file_size: Option<u64>,
    /// Expected raw NAR hash, when known.
    pub expected_nar_hash: Option<NixSha256>,
    /// Expected raw NAR size, when known.
    pub expected_nar_size: Option<u64>,
    /// Full reference store paths (unsorted; normalized by the engine).
    pub references: Vec<String>,
    /// Deriver store path, when known.
    pub deriver: Option<String>,
    /// Optional CA field.
    pub ca: Option<String>,
    /// Nix signatures preserved from the pusher.
    pub sigs: Vec<String>,
    /// Provenance metadata.
    pub provenance: CacheProvenance,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Request to register metadata for an already-stored NAR (dedup/PoP path).
#[derive(Debug, Clone)]
pub struct CacheMetadataPushRequest {
    /// Target namespace.
    pub namespace: CacheNamespace,
    /// Candidate manifest.
    pub manifest: CacheManifest,
    /// Proof-of-possession evidence.
    pub proof: PossessionProof,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// GC request.
#[derive(Debug, Clone)]
pub struct CacheGcRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Plan only; no metadata/object mutation.
    pub dry_run: bool,
    /// Optional grace override in seconds.
    pub grace_secs: Option<u64>,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Pin request.
#[derive(Debug, Clone)]
pub struct CachePinRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Store path to pin.
    pub store_path: String,
    /// Pin the full reference closure.
    pub closure: bool,
    /// Owner label (defaults to actor label or `local`).
    pub owner: Option<String>,
    /// Pin kind.
    pub kind: CachePinKind,
    /// Optional TTL in seconds.
    pub ttl_secs: Option<u64>,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Unpin request.
#[derive(Debug, Clone)]
pub struct CacheUnpinRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Specific pin ids.
    pub ids: Vec<Uuid>,
    /// Or all pins for a store path.
    pub store_path: Option<String>,
    /// Or all pins by owner.
    pub owner: Option<String>,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Verify request.
#[derive(Debug, Clone)]
pub struct CacheVerifyRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Optional subset of store paths (empty = all).
    pub store_paths: Vec<String>,
    /// Whether to verify cached HTTP variants too.
    pub verify_variants: bool,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Non-destructive scrub request.
#[derive(Debug, Clone)]
pub struct CacheScrubRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Optional subset of store paths (empty = all).
    pub store_paths: Vec<String>,
    /// Whether to verify cached HTTP variants too.
    pub verify_variants: bool,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Repair/self-heal request.
#[derive(Debug, Clone)]
pub struct CacheRepairRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Optional subset of store paths (empty = all).
    pub store_paths: Vec<String>,
    /// Whether to verify cached HTTP variants too.
    pub verify_variants: bool,
    /// Report actions without mutating storage/index.
    pub dry_run: bool,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

#[derive(Debug, Clone, Default)]
struct ScrubScan {
    manifests_checked: u64,
    chunks_checked: u64,
    variants_checked: u64,
    issues: Vec<CacheVerifyIssue>,
    orphan_manifest_hashes: Vec<ArtifactHash>,
    orphan_chunk_records: Vec<ChunkRecord>,
}

/// Export request.
#[derive(Debug, Clone)]
pub struct CacheExportRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Destination directory.
    pub destination: PathBuf,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Delete request.
#[derive(Debug, Clone)]
pub struct CacheDeleteRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Store paths to delete.
    pub store_paths: Vec<String>,
    /// Delete the entire namespace.
    pub delete_namespace: bool,
    /// Safe reason label.
    pub reason: String,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Rebuild-index request.
#[derive(Debug, Clone)]
pub struct CacheRebuildRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Reset the namespace's index entries before repopulating.
    pub reset: bool,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Native Nix-store push request.
#[derive(Debug, Clone)]
pub struct CacheNixPushRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Root store path.
    pub root: String,
    /// Push the complete reference closure instead of only `root`.
    pub closure: bool,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Request to rotate a namespace into overlap signing with a new key.
#[derive(Debug, Clone)]
pub struct CacheKeyRotateRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// New primary key id (must be loaded by the signer).
    pub new_key: String,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Request to retire one active signing key.
#[derive(Debug, Clone)]
pub struct CacheKeyRetireRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Active key id to retire (must not be the primary key).
    pub key: String,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Request to revoke a key id/trusted Nix key for a namespace.
#[derive(Debug, Clone)]
pub struct CacheKeyRevokeRequest {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Key id to revoke.
    pub key_name: String,
    /// Optional pinned public key `<name>:<base64>`.
    pub public_key: Option<String>,
    /// Safe revocation reason label.
    pub reason: String,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Zero-I/O cache application service.
#[derive(Clone)]
pub struct CacheService {
    ports: CachePorts,
    options: CacheServiceOptions,
    node_signer: Option<Arc<NodeKeypair>>,
    audit: Option<Arc<dyn AuditStorePort>>,
    events: Option<Arc<dyn EventSink>>,
    namespace_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    signing_config: CacheSigningConfig,
    memory_key_state: Arc<Mutex<HashMap<String, CacheKeyState>>>,
}

impl std::fmt::Debug for CacheService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheService")
            .field("options", &self.options)
            .field("has_node_signer", &self.node_signer.is_some())
            .field("has_audit", &self.audit.is_some())
            .field("has_events", &self.events.is_some())
            .finish_non_exhaustive()
    }
}

impl CacheService {
    /// Builds the service over cache ports and options.
    pub fn new(ports: CachePorts, options: CacheServiceOptions) -> Self {
        Self {
            ports,
            options,
            node_signer: None,
            audit: None,
            events: None,
            namespace_locks: Arc::new(Mutex::new(HashMap::new())),
            signing_config: CacheSigningConfig::default(),
            memory_key_state: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Binds primary/overlap signing key configuration.
    pub fn with_signing_config(mut self, config: CacheSigningConfig) -> Self {
        self.signing_config = config;
        self
    }

    /// Attaches the node keypair used to sign cache manifests.
    pub fn with_node_signer(mut self, signer: Arc<NodeKeypair>) -> Self {
        self.node_signer = Some(signer);
        self
    }

    /// Attaches an audit store for cache audit entries.
    pub fn with_audit_store(mut self, audit: Arc<dyn AuditStorePort>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Attaches an event sink for cache events.
    pub fn with_event_sink(mut self, events: Arc<dyn EventSink>) -> Self {
        self.events = Some(events);
        self
    }

    /// Effective options.
    pub fn options(&self) -> &CacheServiceOptions {
        &self.options
    }

    /// Ports bundle (kept for runtime adapters that need concrete storage).
    pub fn ports(&self) -> &CachePorts {
        &self.ports
    }

    /// Attaches an optional Nix export port (used by native `cache push`).
    pub fn with_nix_export(mut self, nix_export: Arc<dyn CacheNixExportPort>) -> Self {
        self.ports.nix_export = Some(nix_export);
        self
    }

    /// Attaches a Nix signer port.
    pub fn with_nix_signer(mut self, signer: Arc<dyn CacheNixSignerPort>) -> Self {
        self.ports.signer = Some(signer);
        self
    }

    /// Current clock time.
    pub fn now(&self) -> Timestamp {
        self.ports.clock.now()
    }

    /// Node identity used to sign manifests, when configured.
    pub fn node_signer_id(&self) -> Option<nod_domain::identity::NodeId> {
        self.node_signer.as_ref().map(|key| key.node_id())
    }

    /// Resolves a configured namespace record (including trust-source
    /// overrides) or returns a typed cache error.
    pub async fn namespace_record_checked(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CacheNamespaceRecord, NodError> {
        self.require_namespace(namespace).await
    }

    /// Validates an incoming peer/upstream manifest against namespace trust
    /// and signature policies.
    pub async fn verify_incoming_manifest(
        &self,
        namespace: &CacheNamespace,
        manifest: &CacheManifest,
    ) -> Result<CacheNamespaceRecord, NodError> {
        if manifest.namespace != *namespace {
            return Err(ArtifactError::InvalidInput(
                "manifest namespace does not match requested namespace".into(),
            )
            .into());
        }
        let record = self.require_namespace(namespace).await?;
        manifest.validate(&self.options.limits)?;
        record.trust.verify_manifest(manifest)?;
        self.verify_nix_signatures_checked(namespace, &record.trust, manifest)
            .await?;
        Ok(record)
    }

    /// Verifies Nix signatures, signs a locally synthesized/Tier 0 manifest
    /// with the node identity, validates trust and returns its canonical hash.
    pub async fn finalize_local_manifest(
        &self,
        namespace: &CacheNamespace,
        mut manifest: CacheManifest,
    ) -> Result<(CacheManifest, ArtifactHash), NodError> {
        if manifest.namespace != *namespace {
            return Err(ArtifactError::InvalidInput(
                "manifest namespace does not match requested namespace".into(),
            )
            .into());
        }
        let record = self.require_namespace(namespace).await?;
        manifest.validate(&self.options.limits)?;
        self.verify_nix_signatures_checked(namespace, &record.trust, &manifest)
            .await?;
        if manifest.manifest_sig.is_none() {
            let signer = self.node_signer.as_ref().ok_or_else(|| {
                NodError::artifact(
                    "cache.signer_unavailable",
                    "no node identity signer is configured for cache manifests",
                )
            })?;
            manifest.sign(signer)?;
        }
        manifest.validate(&self.options.limits)?;
        record.trust.verify_manifest(&manifest)?;
        let bytes = manifest.canonical_bytes()?;
        let hash = ArtifactHash::of_bytes(&bytes);
        Ok((manifest, hash))
    }

    /// Loads and trust-verifies a stored manifest for serving.
    pub async fn lookup_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError> {
        validate_nix_store_path(store_path)?;
        let record = self.require_namespace(namespace).await?;
        let Some(entry) = self
            .ports
            .index
            .get_store_path(namespace, store_path)
            .await?
        else {
            return Ok(None);
        };
        entry.manifest.validate(&self.options.limits)?;
        record.trust.verify_manifest(&entry.manifest)?;
        self.verify_nix_signatures_checked(namespace, &record.trust, &entry.manifest)
            .await?;
        Ok(Some(entry))
    }

    /// Reads and verifies one raw chunk referenced by a stored manifest.
    pub async fn read_manifest_chunk(
        &self,
        namespace: &CacheNamespace,
        manifest: &CacheManifest,
        chunk_index: u32,
    ) -> Result<Vec<u8>, NodError> {
        let record = self.require_namespace(namespace).await?;
        let chunk = manifest.chunks.get(chunk_index as usize).ok_or_else(|| {
            ArtifactError::InvalidInput(format!(
                "chunk index {chunk_index} is out of range for manifest"
            ))
        })?;
        let chunk_record = self
            .ports
            .index
            .get_chunk(namespace, &chunk.content_hash)
            .await?
            .ok_or_else(|| {
                NodError::artifact(
                    "cache.missing_chunk",
                    format!("chunk {} is missing from the index", chunk.content_hash),
                )
            })?;
        let raw = self
            .ports
            .data
            .read_chunk_raw(namespace, record.chunk_pool, &chunk_record)
            .await?;
        if raw.len() as u64 != chunk.raw_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", chunk.raw_len),
                actual: format!("{} bytes", raw.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&raw);
        if actual != chunk.content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: chunk.content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(raw)
    }

    /// Adds additive metrics after verifying the namespace exists.
    pub async fn add_metrics_checked(
        &self,
        namespace: &CacheNamespace,
        delta: &CacheMetrics,
    ) -> Result<(), NodError> {
        self.ports.index.add_metrics(namespace, delta).await
    }

    /// Publishes a domain event through the attached event sink.
    pub fn publish_event(&self, event: Event) {
        self.emit_event(event);
    }

    /// Publishes a usage/metering event through the attached sink.
    pub fn publish_usage(&self, event: CacheUsageEvent) {
        self.emit_usage(event);
    }

    /// Records an audit entry with bounded safe detail.
    pub async fn audit_cache_operation(
        &self,
        context: &CacheOperationContext,
        capability: &str,
        operation: &str,
        outcome: &str,
        detail: String,
        started: Instant,
    ) -> Result<(), NodError> {
        self.record_audit(context, capability, operation, outcome, detail, started)
            .await
    }

    async fn lock_namespace(&self, namespace: &CacheNamespace) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.namespace_locks.lock().await;
            locks
                .entry(namespace.as_str().to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    async fn require_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CacheNamespaceRecord, NodError> {
        match self.ports.index.get_namespace(namespace).await? {
            Some(mut record) => {
                if let Some(source) = &self.ports.trust_source {
                    if let Some(policy) = source.trust_policy(&record.namespace)? {
                        policy.validate()?;
                        record.trust = policy;
                    }
                }
                record.validate()?;
                Ok(record)
            }
            None => Err(NodError::artifact(
                "cache.namespace",
                format!("cache namespace `{namespace}` is not configured"),
            )),
        }
    }

    async fn record_audit(
        &self,
        ctx: &CacheOperationContext,
        capability: &str,
        operation: &str,
        outcome: &str,
        detail: String,
        started: Instant,
    ) -> Result<(), NodError> {
        let Some(store) = &self.audit else {
            return Ok(());
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut entry = AuditEntry::new("local", AuditOperation::cache(), outcome)
            .with_actor(ctx.actor.clone())
            .with_executor("cache")
            .with_capability(capability)
            .with_duration_ms(duration_ms)
            .with_detail(format!("{operation} {detail}"));
        if let Some(correlation) = &ctx.correlation_id {
            entry = entry.with_correlation_id(correlation.clone());
        }
        store.record(entry).await
    }

    async fn audit_failure(
        &self,
        ctx: &CacheOperationContext,
        capability: &str,
        operation: &str,
        error: &NodError,
        started: Instant,
    ) {
        let detail: String = error.to_string().chars().take(512).collect();
        let _ = self
            .record_audit(ctx, capability, operation, "failed", detail, started)
            .await;
    }

    fn emit_event(&self, event: Event) {
        if let Some(sink) = &self.events {
            sink.emit(event);
        }
    }

    fn emit_usage(&self, event: CacheUsageEvent) {
        self.ports.usage.record(event);
    }

    /// Creates or updates a namespace record from configuration. Audits trust
    /// or quota changes.
    pub async fn configure_namespace(
        &self,
        mut record: CacheNamespaceRecord,
        context: &CacheOperationContext,
    ) -> Result<CacheNamespaceRecord, NodError> {
        record.validate()?;
        let started = Instant::now();
        let _guard = self.lock_namespace(&record.namespace).await;
        let existing = self.ports.index.get_namespace(&record.namespace).await?;
        if let Some(existing) = &existing {
            record.created_at = existing.created_at;
            if existing.trust != record.trust || existing.quota != record.quota {
                let detail = format!(
                    "namespace={} trust_changed={} quota_changed={}",
                    record.namespace,
                    existing.trust != record.trust,
                    existing.quota != record.quota
                );
                self.record_audit(
                    context,
                    "cache.status",
                    "configure_namespace",
                    "completed",
                    detail,
                    started,
                )
                .await?;
            }
        }
        self.ports.index.upsert_namespace(&record).await?;
        Ok(record)
    }

    /// Fetches a namespace record.
    pub async fn namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CacheNamespaceRecord, NodError> {
        self.require_namespace(namespace).await
    }

    /// Returns a status summary for one namespace.
    pub async fn status(
        &self,
        namespace: &CacheNamespace,
        http_listen: Option<String>,
    ) -> Result<CacheStatus, NodError> {
        let record = self.require_namespace(namespace).await?;
        let metrics = self.ports.index.metrics(namespace).await?;
        let manifests = self.ports.index.list_manifests(namespace).await?;
        let chunks = self.ports.index.list_chunks(namespace).await?;
        let variants = self.ports.index.list_variants(namespace).await?;
        let pins = self.ports.index.list_pins(namespace).await?;
        let uploads = self.ports.index.list_uploads(namespace).await?;
        let conflicts = self.ports.index.list_conflicts(namespace).await?;
        let now = self.now();
        let active_pins = pins.iter().filter(|pin| !pin.is_expired(now)).count() as u64;
        let active_uploads = uploads
            .iter()
            .filter(|txn| !txn.is_expired(now) && txn.state != UploadState::Failed)
            .count() as u64;
        let encoded_chunks = chunks
            .iter()
            .map(|chunk| chunk.encodings.len() as u64)
            .sum::<u64>();
        let used_bytes = metrics.used_bytes;
        let available_bytes = record.quota.max_bytes.saturating_sub(used_bytes);
        let mut status_metrics = metrics;
        status_metrics.manifests = manifests.len() as u64;
        status_metrics.chunks = chunks.len() as u64;
        status_metrics.variants = variants.len() as u64;
        status_metrics.pins = active_pins;
        Ok(CacheStatus {
            namespace: namespace.clone(),
            chunk_pool: record.chunk_pool,
            quota: record.quota.clone(),
            manifests: manifests.len() as u64,
            chunks: chunks.len() as u64,
            encoded_chunks,
            variants: variants.len() as u64,
            pins: active_pins,
            active_uploads,
            conflicts: conflicts.len() as u64,
            used_bytes,
            available_bytes,
            metrics: status_metrics,
            http_listen,
            tier0: nod_domain::cache::peer::CacheTier0Status::default(),
            staging: nod_domain::cache::peer::CacheStageStats::default(),
            tier1b: nod_domain::cache::peer::CachePeerCacheStats::default(),
            seeding: nod_domain::cache::peer::CacheSeedingStatus::default(),
            build_through: nod_domain::cache::build_through::CacheBuildThroughStatus::default(),
        })
    }

    async fn check_closure_complete(
        &self,
        namespace: &CacheNamespace,
        record: &CacheNamespaceRecord,
        store_path: &str,
        references: &[String],
    ) -> Result<(), NodError> {
        if !record.trust.require_closure_complete {
            return Ok(());
        }
        for reference in references {
            if reference == store_path {
                continue;
            }
            if self
                .ports
                .index
                .get_store_path(namespace, reference)
                .await?
                .is_none()
            {
                return Err(ArtifactError::ClosureIncomplete(format!(
                    "store path {store_path} references {reference} which is not present in namespace {namespace}"
                ))
                .into());
            }
        }
        Ok(())
    }

    fn normalize_references(
        store_path: &str,
        references: &[String],
    ) -> Result<Vec<String>, NodError> {
        validate_nix_store_path(store_path)?;
        let mut out = Vec::with_capacity(references.len());
        for reference in references {
            validate_nix_store_path(reference)?;
            out.push(reference.clone());
        }
        out.sort();
        out.dedup();
        // Self references are allowed by Nix, keep them as supplied.
        Ok(out)
    }

    async fn cleanup_created_encodings(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        chunk_records: &[ChunkRecord],
        new_encodings: &[ArtifactHash],
    ) {
        let wanted: BTreeSet<ArtifactHash> = new_encodings.iter().copied().collect();
        for record in chunk_records {
            for encoding in &record.encodings {
                if wanted.contains(&encoding.encoded_hash) {
                    let _ = self
                        .ports
                        .storage
                        .remove_encoded_chunk(namespace, pool, encoding)
                        .await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn abort_upload(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        txn_id: Option<Uuid>,
        chunk_records: &[ChunkRecord],
        new_encodings: &[ArtifactHash],
        manifest_object: Option<&ArtifactHash>,
        keep_storage: bool,
    ) {
        if !keep_storage {
            if let Some(hash) = manifest_object {
                let _ = self
                    .ports
                    .storage
                    .remove_manifest_object(namespace, hash)
                    .await;
            }
            self.cleanup_created_encodings(namespace, pool, chunk_records, new_encodings)
                .await;
        }
        if let Some(id) = txn_id {
            let _ = self.ports.index.remove_upload(namespace, id).await;
        }
    }

    fn default_key_state(&self, namespace: &CacheNamespace) -> Result<CacheKeyState, NodError> {
        let _ = namespace;
        self.signing_config.validate()?;
        let loaded: Vec<String> = match &self.ports.signer {
            Some(signer) => signer
                .public_keys()
                .into_iter()
                .map(|public_key| {
                    nod_domain::artifact::parse_nix_public_key(&public_key)
                        .map(|(name, _)| name)
                        .map_err(|error| {
                            NodError::config(format!(
                                "cache signer returned invalid public key: {error}"
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        let mut state = CacheKeyState {
            version: CACHE_KEY_STATE_VERSION,
            ..Default::default()
        };
        if self.signing_config.is_configured() {
            let Some(_signer) = &self.ports.signer else {
                return Err(NodError::config(
                    "cache.signing requires at least one configured signing_key_paths entry",
                ));
            };
            let primary = match &self.signing_config.primary_key {
                Some(primary) => primary.clone(),
                None => loaded
                    .iter()
                    .find(|key| {
                        !self
                            .signing_config
                            .overlap_keys
                            .iter()
                            .any(|overlap| overlap == *key)
                    })
                    .cloned()
                    .or_else(|| loaded.first().cloned())
                    .ok_or_else(|| {
                        NodError::config(
                            "cache.signing requires a primary key but no signing keys are loaded",
                        )
                    })?,
            };
            if !loaded.contains(&primary) {
                return Err(NodError::config(format!(
                    "cache.signing.primary_key `{primary}` is not loaded by the signer"
                )));
            }
            for key in &self.signing_config.overlap_keys {
                if key == &primary {
                    return Err(NodError::config(
                        "cache.signing.overlap_keys must not repeat primary_key",
                    ));
                }
                if !loaded.contains(key) {
                    return Err(NodError::config(format!(
                        "cache.signing.overlap_keys `{key}` is not loaded by the signer"
                    )));
                }
            }
            state.primary_key = Some(primary.clone());
            state.active_keys.push(primary);
            for key in &self.signing_config.overlap_keys {
                if !state.active_keys.contains(key) {
                    state.active_keys.push(key.clone());
                }
            }
        } else if let Some(first) = loaded.first() {
            state.primary_key = Some(first.clone());
            state.active_keys = loaded;
        }
        state.validate()?;
        Ok(state)
    }

    async fn read_key_state(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Option<CacheKeyState>, NodError> {
        if let Some(port) = &self.ports.key_state {
            let state = port.load(namespace)?;
            if let Some(state) = &state {
                state.validate()?;
            }
            return Ok(state);
        }
        let map = self.memory_key_state.lock().await;
        Ok(map.get(namespace.as_str()).cloned())
    }

    async fn write_key_state(
        &self,
        namespace: &CacheNamespace,
        state: &CacheKeyState,
    ) -> Result<(), NodError> {
        state.validate()?;
        if let Some(port) = &self.ports.key_state {
            port.save(namespace, state)?;
        } else {
            let mut map = self.memory_key_state.lock().await;
            map.insert(namespace.as_str().to_string(), state.clone());
        }
        Ok(())
    }

    async fn ensure_key_state(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CacheKeyState, NodError> {
        if let Some(state) = self.read_key_state(namespace).await? {
            self.validate_key_state_against_signer(namespace, &state)?;
            return Ok(state);
        }
        let state = self.default_key_state(namespace)?;
        self.write_key_state(namespace, &state).await?;
        Ok(state)
    }

    fn validate_key_state_against_signer(
        &self,
        namespace: &CacheNamespace,
        state: &CacheKeyState,
    ) -> Result<(), NodError> {
        let _ = namespace;
        state.validate()?;
        if state.active_keys.is_empty() && state.primary_key.is_none() {
            return Ok(());
        }
        let loaded: BTreeSet<String> = match &self.ports.signer {
            Some(signer) => signer
                .public_keys()
                .into_iter()
                .map(|public_key| {
                    nod_domain::artifact::parse_nix_public_key(&public_key)
                        .map(|(name, _)| name)
                        .map_err(|error| {
                            NodError::config(format!(
                                "cache signer returned invalid public key: {error}"
                            ))
                        })
                })
                .collect::<Result<BTreeSet<_>, _>>()?,
            None => BTreeSet::new(),
        };
        for key in &state.active_keys {
            if !loaded.contains(key) {
                return Err(NodError::config(format!(
                    "active cache signing key `{key}` is not loaded by the signer"
                )));
            }
        }
        if let Some(primary) = &state.primary_key {
            if !loaded.contains(primary) {
                return Err(NodError::config(format!(
                    "primary cache signing key `{primary}` is not loaded by the signer"
                )));
            }
        }
        Ok(())
    }

    /// Initializes and validates the persisted key lifecycle state at startup.
    pub async fn initialize_key_state(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CacheKeysReport, NodError> {
        self.require_namespace(namespace).await?;
        let state = self.ensure_key_state(namespace).await?;
        self.keys_report(namespace, &state).await
    }

    async fn revoked_key_names(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<BTreeSet<String>, NodError> {
        Ok(self.ensure_key_state(namespace).await?.revoked_key_names())
    }

    async fn verify_nix_signatures_checked(
        &self,
        namespace: &CacheNamespace,
        trust: &CacheTrustPolicy,
        manifest: &CacheManifest,
    ) -> Result<(), NodError> {
        let revoked = self.revoked_key_names(namespace).await?;
        trust.verify_nix_signatures_with_revoked(manifest, &revoked)?;
        Ok(())
    }

    fn signing_key_records(
        &self,
        state: &CacheKeyState,
    ) -> Result<Vec<CacheSigningKeyRecord>, NodError> {
        let revoked = state.revoked_key_names();
        let mut records = Vec::new();
        let mut seen = BTreeSet::new();
        if let Some(signer) = &self.ports.signer {
            for public_key in signer.public_keys() {
                let (key_name, _) = nod_domain::artifact::parse_nix_public_key(&public_key)?;
                if !seen.insert(key_name.clone()) {
                    continue;
                }
                records.push(CacheSigningKeyRecord {
                    key_name: key_name.clone(),
                    public_key,
                    active: state.active_keys.contains(&key_name),
                    primary: state.primary_key.as_deref() == Some(key_name.as_str()),
                    retired: state.retired_keys.contains(&key_name),
                    revoked: revoked.contains(&key_name),
                    loaded: true,
                });
            }
        }
        Ok(records)
    }

    async fn keys_report(
        &self,
        namespace: &CacheNamespace,
        state: &CacheKeyState,
    ) -> Result<CacheKeysReport, NodError> {
        Ok(CacheKeysReport {
            namespace: namespace.clone(),
            signer_available: self.ports.signer.is_some(),
            primary_key: state.primary_key.clone(),
            active_keys: state.ordered_active_keys(),
            retired_keys: state.retired_keys.clone(),
            revoked_keys: state.revocations.clone(),
            keys: self.signing_key_records(state)?,
        })
    }

    /// Lists cache signing-key lifecycle/revocations for a namespace.
    pub async fn keys(&self, namespace: &CacheNamespace) -> Result<CacheKeysReport, NodError> {
        self.require_namespace(namespace).await?;
        let state = self.ensure_key_state(namespace).await?;
        self.keys_report(namespace, &state).await
    }

    async fn audit_key_change(
        &self,
        capability: &str,
        operation: &str,
        context: &CacheOperationContext,
        detail: String,
        started: Instant,
    ) -> Result<(), NodError> {
        self.record_audit(context, capability, operation, "completed", detail, started)
            .await
    }

    /// Starts rotation overlap by making `new_key` primary while keeping the
    /// previous active keys signing until explicitly retired.
    pub async fn rotate_key(
        &self,
        request: CacheKeyRotateRequest,
    ) -> Result<CacheKeysReport, NodError> {
        let started = Instant::now();
        validate_key_name(&request.new_key)?;
        self.require_namespace(&request.namespace).await?;
        let _guard = self.lock_namespace(&request.namespace).await;
        let mut state = self.ensure_key_state(&request.namespace).await?;
        if state.revoked_key_names().contains(&request.new_key) {
            return Err(NodError::artifact(
                "cache.keys.revoked",
                format!("cache key `{}` is revoked", request.new_key),
            ));
        }
        if state.retired_keys.contains(&request.new_key) {
            return Err(NodError::artifact(
                "cache.keys.retired",
                format!("cache key `{}` is retired", request.new_key),
            ));
        }
        let signer = self.ports.signer.as_ref().ok_or_else(|| {
            NodError::artifact(
                "cache.keys.signer_unavailable",
                "no Nix cache signer is configured",
            )
        })?;
        let loaded: BTreeSet<String> = signer
            .public_keys()
            .into_iter()
            .map(|public_key| {
                nod_domain::artifact::parse_nix_public_key(&public_key)
                    .map(|(name, _)| name)
                    .map_err(|error| NodError::config(error.to_string()))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        if !loaded.contains(&request.new_key) {
            return Err(NodError::artifact(
                "cache.keys.unknown",
                format!("cache signing key `{}` is not loaded", request.new_key),
            ));
        }
        if state.primary_key.as_deref() == Some(request.new_key.as_str())
            && state.active_keys.contains(&request.new_key)
        {
            return self.keys_report(&request.namespace, &state).await;
        }
        let mut active = Vec::with_capacity(state.active_keys.len() + 1);
        active.push(request.new_key.clone());
        for key in &state.active_keys {
            if key != &request.new_key {
                active.push(key.clone());
            }
        }
        state.active_keys = active;
        state.primary_key = Some(request.new_key.clone());
        state.validate()?;
        self.write_key_state(&request.namespace, &state).await?;
        let report = self.keys_report(&request.namespace, &state).await?;
        self.emit_event(Event::CacheKeysRotated {
            namespace: request.namespace.to_string(),
            new_key: request.new_key.clone(),
            active_keys: report.active_keys.clone(),
        });
        let _ = self
            .audit_key_change(
                "cache_key_rotate",
                "rotate",
                &request.context,
                format!(
                    "namespace={} new_key={} active_keys={}",
                    request.namespace,
                    request.new_key,
                    report.active_keys.join(",")
                ),
                started,
            )
            .await;
        Ok(report)
    }

    /// Retires an active non-primary key from signing (rotation completion).
    pub async fn retire_key(
        &self,
        request: CacheKeyRetireRequest,
    ) -> Result<CacheKeysReport, NodError> {
        let started = Instant::now();
        validate_key_name(&request.key)?;
        self.require_namespace(&request.namespace).await?;
        let _guard = self.lock_namespace(&request.namespace).await;
        let mut state = self.ensure_key_state(&request.namespace).await?;
        if !state.active_keys.contains(&request.key) {
            return Err(NodError::artifact(
                "cache.keys.not_active",
                format!("cache key `{}` is not active", request.key),
            ));
        }
        if state.primary_key.as_deref() == Some(request.key.as_str()) {
            return Err(NodError::artifact(
                "cache.keys.primary",
                format!(
                    "cache key `{}` is primary; rotate to a new primary before retiring it",
                    request.key
                ),
            ));
        }
        state.active_keys.retain(|key| key != &request.key);
        if !state.retired_keys.contains(&request.key) {
            state.retired_keys.push(request.key.clone());
            state.retired_keys.sort();
        }
        state.validate()?;
        self.write_key_state(&request.namespace, &state).await?;
        let report = self.keys_report(&request.namespace, &state).await?;
        self.emit_event(Event::CacheKeysRetired {
            namespace: request.namespace.to_string(),
            key_name: request.key.clone(),
            active_keys: report.active_keys.clone(),
        });
        let _ = self
            .audit_key_change(
                "cache_key_retire",
                "retire",
                &request.context,
                format!(
                    "namespace={} retired_key={} active_keys={}",
                    request.namespace,
                    request.key,
                    report.active_keys.join(",")
                ),
                started,
            )
            .await;
        Ok(report)
    }

    /// Revokes a key id/trusted Nix key for a namespace (fail-closed).
    pub async fn revoke_key(
        &self,
        request: CacheKeyRevokeRequest,
    ) -> Result<CacheKeysReport, NodError> {
        let started = Instant::now();
        validate_key_name(&request.key_name)?;
        if request.reason.is_empty()
            || request.reason.len() > 128
            || request.reason.trim() != request.reason
            || request
                .reason
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(NodError::config(
                "cache key revocation reason must be a bounded token without whitespace",
            ));
        }
        if let Some(public_key) = &request.public_key {
            let (name, _) = nod_domain::artifact::parse_nix_public_key(public_key)?;
            if name != request.key_name {
                return Err(NodError::artifact(
                    "cache.keys.invalid",
                    "revocation public key name does not match key_name",
                ));
            }
        }
        self.require_namespace(&request.namespace).await?;
        let _guard = self.lock_namespace(&request.namespace).await;
        let mut state = self.ensure_key_state(&request.namespace).await?;
        if let Some(existing) = state
            .revocations
            .iter()
            .find(|record| record.key_name == request.key_name)
        {
            if existing.public_key != request.public_key
                && request.public_key.is_some()
                && existing.public_key.is_some()
            {
                return Err(NodError::artifact(
                    "cache.keys.revoked_mismatch",
                    "cache key is already revoked with a different public key",
                ));
            }
            return self.keys_report(&request.namespace, &state).await;
        }
        state.active_keys.retain(|key| key != &request.key_name);
        state.retired_keys.retain(|key| key != &request.key_name);
        if state.primary_key.as_deref() == Some(request.key_name.as_str()) {
            state.primary_key = state.active_keys.first().cloned();
        }
        state.revocations.push(CacheKeyRevocation {
            key_name: request.key_name.clone(),
            public_key: request.public_key.clone(),
            revoked_at: self.now(),
            reason: request.reason.clone(),
        });
        state
            .revocations
            .sort_by(|left, right| left.key_name.cmp(&right.key_name));
        state.validate()?;
        self.write_key_state(&request.namespace, &state).await?;
        let report = self.keys_report(&request.namespace, &state).await?;
        self.emit_event(Event::CacheKeyRevoked {
            namespace: request.namespace.to_string(),
            key_name: request.key_name.clone(),
            reason: request.reason.clone(),
        });
        let _ = self
            .audit_key_change(
                "cache_key_revoke",
                "revoke",
                &request.context,
                format!(
                    "namespace={} revoked_key={} reason={}",
                    request.namespace, request.key_name, request.reason
                ),
                started,
            )
            .await;
        Ok(report)
    }

    /// Signs a store-path fingerprint with the active lifecycle keys (used by
    /// build-through policy when active signing is enabled).
    pub async fn signing_signatures(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        nar_hash: NixSha256,
        nar_size: u64,
        references: &[String],
    ) -> Result<Vec<String>, NodError> {
        let state = self.ensure_key_state(namespace).await?;
        let active = state.ordered_active_keys();
        if active.is_empty() {
            return Ok(Vec::new());
        }
        let signer = self.ports.signer.as_ref().ok_or_else(|| {
            NodError::artifact(
                "cache.keys.signer_unavailable",
                "no Nix cache signer is configured",
            )
        })?;
        let fingerprint = nod_domain::cache::nix::store_path_fingerprint(
            store_path, nar_hash, nar_size, references,
        )?;
        let revoked = state.revoked_key_names();
        let mut signatures = Vec::new();
        for signature in signer.sign_fingerprint_for_keys(&fingerprint, &active)? {
            if let Some((name, _)) = signature.split_once(':') {
                if !revoked.contains(name) && !signatures.contains(&signature) {
                    signatures.push(signature);
                }
            }
        }
        Ok(signatures)
    }

    async fn final_signatures(
        &self,
        namespace: &CacheNamespace,
        manifest: &CacheManifest,
    ) -> Result<Vec<String>, NodError> {
        let state = self.ensure_key_state(namespace).await?;
        let revoked = state.revoked_key_names();
        let mut signatures: Vec<String> = Vec::new();
        for signature in &manifest.sigs {
            let allowed = signature
                .split_once(':')
                .is_some_and(|(name, _)| !revoked.contains(name));
            if allowed && !signatures.contains(signature) {
                signatures.push(signature.clone());
            }
        }
        if let Some(signer) = &self.ports.signer {
            let active = state.ordered_active_keys();
            if !active.is_empty() {
                let fingerprint = manifest.fingerprint()?;
                for signature in signer.sign_fingerprint_for_keys(&fingerprint, &active)? {
                    let allowed = signature
                        .split_once(':')
                        .is_some_and(|(name, _)| !revoked.contains(name));
                    if allowed && !signatures.contains(&signature) {
                        signatures.push(signature);
                    }
                }
            }
        }
        Ok(signatures)
    }

    /// Pushes one raw/compressed NAR through the upload transaction state
    /// machine and commits it atomically.
    pub async fn push_nar(&self, request: CachePushRequest) -> Result<CachePushOutcome, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        namespace.validate()?;
        let _guard = self.lock_namespace(&namespace).await;
        let now = self.now();
        let audit_context = request.context.clone();
        let result = self.push_nar_locked(request, now).await;
        match &result {
            Ok(outcome) => {
                self.emit_event(Event::CacheUploadCommitted {
                    namespace: namespace.to_string(),
                    store_path_hash: store_path_hash(&outcome.store_path)
                        .unwrap_or("unknown")
                        .to_string(),
                    nar_hash: outcome.nar_hash.to_narinfo(),
                    bytes_stored: outcome.bytes_stored,
                });
                self.record_audit(
                    &audit_context,
                    "cache.push",
                    "push",
                    "completed",
                    format!(
                        "namespace={} path_hash={} chunks_written={} chunks_dedup={} bytes={} idempotent={}",
                        namespace,
                        store_path_hash(&outcome.store_path).unwrap_or("unknown"),
                        outcome.chunks_written,
                        outcome.chunks_deduplicated,
                        outcome.bytes_stored,
                        outcome.idempotent
                    ),
                    started,
                )
                .await
                .ok();
                Ok(outcome.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.push", "push", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn push_nar_locked(
        &self,
        request: CachePushRequest,
        now: Timestamp,
    ) -> Result<CachePushOutcome, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        let pool = record.chunk_pool;
        let references = Self::normalize_references(&request.store_path, &request.references)?;
        self.check_closure_complete(&namespace, &record, &request.store_path, &references)
            .await?;
        if let Some(deriver) = &request.deriver {
            validate_nix_store_path(deriver)?;
        }
        if let Some(ca) = &request.ca {
            nod_domain::cache::validate_ca_field(ca)?;
        }
        let metrics_before = self.ports.index.metrics(&namespace).await?;
        let existing_before = self
            .ports
            .index
            .get_store_path(&namespace, &request.store_path)
            .await?;
        let estimated_nar_size = request
            .expected_nar_size
            .or(request.source_file_size)
            .unwrap_or(0);
        if estimated_nar_size > 0 {
            record
                .quota
                .check_bytes(metrics_before.used_bytes, estimated_nar_size)?;
        }
        if existing_before.is_none() && metrics_before.manifests >= record.quota.max_manifests {
            return Err(ArtifactError::LimitExceeded(format!(
                "cache manifest quota exceeded ({} > {})",
                metrics_before.manifests.saturating_add(1),
                record.quota.max_manifests
            ))
            .into());
        }
        let required_disk = estimated_nar_size
            .saturating_add(estimated_nar_size / 2)
            .saturating_add(1024 * 1024);
        let available = self.ports.storage.available_bytes().await?;
        if available < required_disk {
            return Err(ArtifactError::DiskSpace {
                required: required_disk,
                available,
            }
            .into());
        }
        let txn_id = Uuid::new_v4();
        let expires_at = now
            + chrono::Duration::seconds(
                i64::try_from(self.options.upload_txn_ttl_secs).unwrap_or(i64::MAX),
            );
        let txn = UploadTransaction {
            id: txn_id,
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            nar_hash: request.expected_nar_hash,
            nar_size: estimated_nar_size.max(1),
            reserved_bytes: estimated_nar_size,
            state: UploadState::Pending,
            staged_chunks: Vec::new(),
            staged_encodings: Vec::new(),
            actor: request.context.label(),
            correlation_id: request.context.correlation_id.clone(),
            created_at: now,
            expires_at,
        };
        txn.validate()?;
        self.ports.index.create_upload(&txn).await?;
        let ingest_request = CacheNarIngestRequest {
            namespace: namespace.clone(),
            pool,
            source_path: request.nar_path.clone(),
            source_compression: request.source_compression,
            source_file_hash: request.source_file_hash,
            source_file_size: request.source_file_size,
            expected_nar_hash: request.expected_nar_hash,
            expected_nar_size: request.expected_nar_size,
            chunking: self.options.chunking,
            store_compression: self.options.store_compression,
            store_level: self.options.store_level,
            limits: self.options.limits.clone(),
            transaction_id: txn_id,
        };
        let ingest = match self.ports.data.ingest_nar(ingest_request).await {
            Ok(result) => result,
            Err(error) => {
                self.abort_upload(&namespace, pool, Some(txn_id), &[], &[], None, false)
                    .await;
                return Err(error);
            }
        };
        if let (Some(expected), actual) = (request.expected_nar_hash, ingest.nar_hash) {
            if expected != actual {
                self.abort_upload(
                    &namespace,
                    pool,
                    Some(txn_id),
                    &ingest.chunk_records,
                    &ingest.new_encodings,
                    None,
                    false,
                )
                .await;
                return Err(ArtifactError::HashMismatch {
                    expected: expected.to_narinfo(),
                    actual: actual.to_narinfo(),
                }
                .into());
            }
        }
        if let (Some(expected), actual) = (request.expected_nar_size, ingest.nar_size) {
            if expected != actual {
                self.abort_upload(
                    &namespace,
                    pool,
                    Some(txn_id),
                    &ingest.chunk_records,
                    &ingest.new_encodings,
                    None,
                    false,
                )
                .await;
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{expected} bytes"),
                    actual: format!("{actual} bytes"),
                }
                .into());
            }
        }
        let mut manifest = CacheManifest::new(
            namespace.clone(),
            request.store_path.clone(),
            ingest.nar_hash,
            ingest.nar_size,
            self.options.chunking,
            ingest.chunks.clone(),
            references,
            request.deriver.clone(),
            request.ca.clone(),
            request.sigs.clone(),
            request.provenance.clone(),
            now,
        );
        if let Err(error) = manifest.validate(&self.options.limits) {
            self.abort_upload(
                &namespace,
                pool,
                Some(txn_id),
                &ingest.chunk_records,
                &ingest.new_encodings,
                None,
                false,
            )
            .await;
            return Err(error.into());
        }
        if let Some(signer) = &self.node_signer {
            if let Err(error) = manifest.sign(signer) {
                self.abort_upload(
                    &namespace,
                    pool,
                    Some(txn_id),
                    &ingest.chunk_records,
                    &ingest.new_encodings,
                    None,
                    false,
                )
                .await;
                return Err(error.into());
            }
        }
        if let Err(error) = manifest.validate(&self.options.limits) {
            self.abort_upload(
                &namespace,
                pool,
                Some(txn_id),
                &ingest.chunk_records,
                &ingest.new_encodings,
                None,
                false,
            )
            .await;
            return Err(error.into());
        }
        if let Err(error) = record.trust.verify_manifest(&manifest) {
            self.abort_upload(
                &namespace,
                pool,
                Some(txn_id),
                &ingest.chunk_records,
                &ingest.new_encodings,
                None,
                false,
            )
            .await;
            return Err(error.into());
        }
        if let Err(error) = self
            .verify_nix_signatures_checked(&namespace, &record.trust, &manifest)
            .await
        {
            self.abort_upload(
                &namespace,
                pool,
                Some(txn_id),
                &ingest.chunk_records,
                &ingest.new_encodings,
                None,
                false,
            )
            .await;
            return Err(error);
        }
        let final_sigs = match self.final_signatures(&namespace, &manifest).await {
            Ok(sigs) => sigs,
            Err(error) => {
                self.abort_upload(
                    &namespace,
                    pool,
                    Some(txn_id),
                    &ingest.chunk_records,
                    &ingest.new_encodings,
                    None,
                    false,
                )
                .await;
                return Err(error);
            }
        };
        let manifest_bytes = match manifest.canonical_bytes() {
            Ok(bytes) => bytes,
            Err(error) => {
                self.abort_upload(
                    &namespace,
                    pool,
                    Some(txn_id),
                    &ingest.chunk_records,
                    &ingest.new_encodings,
                    None,
                    false,
                )
                .await;
                return Err(error.into());
            }
        };
        let manifest_hash = ArtifactHash::of_bytes(&manifest_bytes);
        let manifest_len = manifest_bytes.len() as u64;
        if let Err(error) = self
            .ports
            .storage
            .put_manifest_object(&namespace, &manifest_hash, &manifest_bytes)
            .await
        {
            self.abort_upload(
                &namespace,
                pool,
                Some(txn_id),
                &ingest.chunk_records,
                &ingest.new_encodings,
                None,
                false,
            )
            .await;
            return Err(error);
        }
        let mut staged = txn.clone();
        staged.state = UploadState::Staged;
        staged.nar_hash = Some(ingest.nar_hash);
        staged.nar_size = ingest.nar_size;
        staged.staged_chunks = ingest.chunks.iter().map(|c| c.content_hash).collect();
        staged.staged_encodings = ingest.new_encodings.clone();
        if let Err(error) = self.ports.index.update_upload(&staged).await {
            self.abort_upload(
                &namespace,
                pool,
                Some(txn_id),
                &ingest.chunk_records,
                &ingest.new_encodings,
                Some(&manifest_hash),
                false,
            )
            .await;
            return Err(error);
        }
        let metrics_delta = CacheMetrics {
            requests: 1,
            bytes_uploaded: ingest.nar_size,
            bytes_deduplicated: ingest.bytes_deduplicated,
            chunks_written: ingest.chunks_written,
            chunks_deduplicated: ingest.chunks_deduplicated,
            ..Default::default()
        };
        let commit = CacheUploadCommit {
            transaction_id: Some(txn_id),
            manifest: manifest.clone(),
            manifest_hash,
            manifest_bytes: manifest_len,
            chunks: ingest.chunk_records.clone(),
            metrics_delta,
            actor: request.context.label(),
            correlation_id: request.context.correlation_id.clone(),
            quarantine_conflict: record.trust.conflict_policy == ConflictPolicy::Quarantine,
            at: now,
        };
        let outcome = match self.ports.index.commit_upload(commit).await {
            Ok(outcome) => outcome,
            Err(error) => {
                self.abort_upload(
                    &namespace,
                    pool,
                    Some(txn_id),
                    &ingest.chunk_records,
                    &ingest.new_encodings,
                    Some(&manifest_hash),
                    false,
                )
                .await;
                return Err(error);
            }
        };
        self.finish_upload_outcome(
            &namespace,
            pool,
            &record,
            manifest,
            manifest_hash,
            manifest_len,
            &final_sigs,
            outcome,
            request.context,
            ingest.chunk_records,
            ingest.new_encodings,
            txn_id,
            now,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_upload_outcome(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        record: &CacheNamespaceRecord,
        manifest: CacheManifest,
        manifest_hash: ArtifactHash,
        manifest_len: u64,
        final_sigs: &[String],
        outcome: CacheCommitOutcome,
        context: CacheOperationContext,
        chunk_records: Vec<ChunkRecord>,
        new_encodings: Vec<ArtifactHash>,
        txn_id: Uuid,
        now: Timestamp,
    ) -> Result<CachePushOutcome, NodError> {
        match outcome.status {
            CacheCommitStatus::Conflict => {
                let quarantine = record.trust.conflict_policy == ConflictPolicy::Quarantine;
                self.abort_upload(
                    namespace,
                    pool,
                    Some(txn_id),
                    &chunk_records,
                    &new_encodings,
                    if quarantine {
                        None
                    } else {
                        Some(&manifest_hash)
                    },
                    quarantine,
                )
                .await;
                let conflict = outcome.conflict.clone();
                let existing_nar = conflict
                    .as_ref()
                    .map(|entry| entry.existing_nar_hash.to_narinfo())
                    .unwrap_or_else(|| "unknown".into());
                self.emit_event(Event::CacheConflictRejected {
                    namespace: namespace.to_string(),
                    store_path_hash: store_path_hash(&manifest.store_path)
                        .unwrap_or("unknown")
                        .to_string(),
                    existing_nar_hash: existing_nar.clone(),
                    incoming_nar_hash: manifest.nar_hash.to_narinfo(),
                });
                self.emit_usage(CacheUsageEvent {
                    namespace: namespace.clone(),
                    operation: CacheUsageOperation::Conflict,
                    bytes_in: manifest.nar_size,
                    bytes_out: 0,
                    bytes_deduplicated: 0,
                    bytes_reclaimed: 0,
                    requests: 1,
                    manifests: 0,
                    chunks: 0,
                    chunks_written: 0,
                    chunks_deduplicated: 0,
                    correlation_id: context.correlation_id.clone(),
                    actor: context.label(),
                    at: now,
                });
                self.emit_usage(CacheUsageEvent {
                    namespace: namespace.clone(),
                    operation: CacheUsageOperation::Upload,
                    bytes_in: manifest.nar_size,
                    bytes_out: 0,
                    bytes_deduplicated: manifest.nar_size,
                    bytes_reclaimed: 0,
                    requests: 1,
                    manifests: 0,
                    chunks: 0,
                    chunks_written: 0,
                    chunks_deduplicated: 0,
                    correlation_id: context.correlation_id.clone(),
                    actor: context.label(),
                    at: now,
                });
                Err(NodError::artifact(
                    "cache.conflict",
                    format!(
                        "store path {} already has NAR {} (incoming {})",
                        manifest.store_path, existing_nar, manifest.nar_hash
                    ),
                ))
            }
            CacheCommitStatus::Committed | CacheCommitStatus::Idempotent => {
                let idempotent = outcome.status == CacheCommitStatus::Idempotent;
                let entry = outcome.entry.clone();
                let stored_manifest = entry.as_ref().map(|e| e.manifest.clone());
                let report = CachePushOutcome {
                    namespace: namespace.clone(),
                    store_path: manifest.store_path.clone(),
                    manifest_hash: entry
                        .as_ref()
                        .map(|e| e.manifest_hash)
                        .unwrap_or(manifest_hash),
                    nar_hash: manifest.nar_hash,
                    nar_size: manifest.nar_size,
                    chunks_total: manifest.chunks.len() as u64,
                    chunks_written: if idempotent {
                        0
                    } else {
                        outcome.chunks_written
                    },
                    chunks_deduplicated: if idempotent {
                        manifest.chunks.len() as u64
                    } else {
                        outcome.chunks_deduplicated
                    },
                    bytes_stored: if idempotent { 0 } else { outcome.bytes_stored },
                    bytes_deduplicated: if idempotent {
                        manifest.nar_size
                    } else {
                        outcome.bytes_deduplicated
                    },
                    signatures: stored_manifest
                        .as_ref()
                        .map(|_| final_sigs.to_vec())
                        .unwrap_or_else(|| final_sigs.to_vec()),
                    idempotent,
                };
                let _ = manifest_len;
                self.emit_usage(CacheUsageEvent {
                    namespace: namespace.clone(),
                    operation: CacheUsageOperation::Upload,
                    bytes_in: manifest.nar_size,
                    bytes_out: 0,
                    bytes_deduplicated: report.bytes_deduplicated,
                    bytes_reclaimed: 0,
                    requests: 1,
                    manifests: if idempotent { 0 } else { 1 },
                    chunks: report.chunks_written + report.chunks_deduplicated,
                    chunks_written: report.chunks_written,
                    chunks_deduplicated: report.chunks_deduplicated,
                    correlation_id: context.correlation_id.clone(),
                    actor: context.label(),
                    at: now,
                });
                Ok(report)
            }
        }
    }

    /// Registers metadata for a NAR already present in the store, enforcing
    /// proof-of-possession and trust policy (native/dedup push path).
    pub async fn push_manifest_only(
        &self,
        request: CacheMetadataPushRequest,
    ) -> Result<CachePushOutcome, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        namespace.validate()?;
        let _guard = self.lock_namespace(&namespace).await;
        let now = self.now();
        let audit_context = request.context.clone();
        let result = self.push_manifest_only_locked(request, now).await;
        match &result {
            Ok(outcome) => {
                self.record_audit(
                    &audit_context,
                    "cache.push",
                    "push_metadata",
                    "completed",
                    format!(
                        "namespace={} path_hash={} chunks_dedup={} bytes_dedup={}",
                        namespace,
                        store_path_hash(&outcome.store_path).unwrap_or("unknown"),
                        outcome.chunks_deduplicated,
                        outcome.bytes_deduplicated
                    ),
                    started,
                )
                .await
                .ok();
                Ok(outcome.clone())
            }
            Err(error) => {
                self.audit_failure(
                    &audit_context,
                    "cache.push",
                    "push_metadata",
                    error,
                    started,
                )
                .await;
                Err(error.clone())
            }
        }
    }

    async fn push_manifest_only_locked(
        &self,
        request: CacheMetadataPushRequest,
        now: Timestamp,
    ) -> Result<CachePushOutcome, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        let pool = record.chunk_pool;
        let mut manifest = request.manifest;
        if manifest.namespace != namespace {
            return Err(ArtifactError::InvalidInput(
                "manifest namespace does not match push namespace".into(),
            )
            .into());
        }
        manifest.validate(&self.options.limits)?;
        self.check_closure_complete(
            &namespace,
            &record,
            &manifest.store_path,
            &manifest.references,
        )
        .await?;
        record.trust.verify_manifest(&manifest)?;
        self.verify_nix_signatures_checked(&namespace, &record.trust, &manifest)
            .await?;
        let manifests = self.ports.index.list_manifests(&namespace).await?;
        let existing = self
            .ports
            .index
            .get_store_path(&namespace, &manifest.store_path)
            .await?;
        let content_exists = manifest.chunks.iter().any(|_chunk| !manifests.is_empty())
            || manifests
                .iter()
                .any(|entry| entry.manifest.nar_hash == manifest.nar_hash)
            || existing
                .as_ref()
                .is_some_and(|entry| entry.manifest.nar_hash == manifest.nar_hash);
        if content_exists && !request.proof.satisfies(record.trust.proof_of_possession) {
            return Err(NodError::artifact(
                "cache.proof_of_possession",
                "proof of possession is required for deduplicated content",
            ));
        }
        let mut chunk_records = Vec::with_capacity(manifest.chunks.len());
        for chunk in &manifest.chunks {
            let Some(record) = self
                .ports
                .index
                .get_chunk(&namespace, &chunk.content_hash)
                .await?
            else {
                return Err(ArtifactError::NotFound(format!(
                    "chunk {} is not present in namespace {namespace}",
                    chunk.content_hash
                ))
                .into());
            };
            chunk_records.push(record);
        }
        // Sign with the node key if the manifest is unsigned and a node
        // signer is available.
        if manifest.manifest_sig.is_none() {
            if let Some(signer) = &self.node_signer {
                manifest.sign(signer)?;
            }
        }
        manifest.validate(&self.options.limits)?;
        record.trust.verify_manifest(&manifest)?;
        let final_sigs = self.final_signatures(&namespace, &manifest).await?;
        let bytes = manifest.canonical_bytes()?;
        let manifest_len = bytes.len() as u64;
        let manifest_hash = ArtifactHash::of_bytes(&bytes);
        self.ports
            .storage
            .put_manifest_object(&namespace, &manifest_hash, &bytes)
            .await?;
        let metrics_delta = CacheMetrics {
            requests: 1,
            chunks_deduplicated: manifest.chunks.len() as u64,
            bytes_deduplicated: manifest.nar_size,
            ..Default::default()
        };
        let commit = CacheUploadCommit {
            transaction_id: None,
            manifest: manifest.clone(),
            manifest_hash,
            manifest_bytes: manifest_len,
            chunks: chunk_records,
            metrics_delta,
            actor: request.context.label(),
            correlation_id: request.context.correlation_id.clone(),
            quarantine_conflict: record.trust.conflict_policy == ConflictPolicy::Quarantine,
            at: now,
        };
        let outcome = match self.ports.index.commit_upload(commit).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = self
                    .ports
                    .storage
                    .remove_manifest_object(&namespace, &manifest_hash)
                    .await;
                return Err(error);
            }
        };
        if outcome.status == CacheCommitStatus::Conflict {
            let quarantine = record.trust.conflict_policy == ConflictPolicy::Quarantine;
            if !quarantine {
                let _ = self
                    .ports
                    .storage
                    .remove_manifest_object(&namespace, &manifest_hash)
                    .await;
            }
            return Err(NodError::artifact(
                "cache.conflict",
                format!(
                    "store path {} conflicts with existing NAR",
                    manifest.store_path
                ),
            ));
        }
        let idempotent = outcome.status == CacheCommitStatus::Idempotent;
        let report = CachePushOutcome {
            namespace: namespace.clone(),
            store_path: manifest.store_path.clone(),
            manifest_hash: outcome
                .entry
                .as_ref()
                .map(|entry| entry.manifest_hash)
                .unwrap_or(manifest_hash),
            nar_hash: manifest.nar_hash,
            nar_size: manifest.nar_size,
            chunks_total: manifest.chunks.len() as u64,
            chunks_written: 0,
            chunks_deduplicated: manifest.chunks.len() as u64,
            bytes_stored: 0,
            bytes_deduplicated: manifest.nar_size,
            signatures: final_sigs,
            idempotent,
        };
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Upload,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: report.bytes_deduplicated,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: if idempotent { 0 } else { 1 },
            chunks: report.chunks_deduplicated,
            chunks_written: 0,
            chunks_deduplicated: report.chunks_deduplicated,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: now,
        });
        let _ = pool;
        Ok(report)
    }

    /// Resolves a store-path hash to a narinfo document and its variant,
    /// lazily generating the requested compression variant under singleflight.
    pub async fn resolve_narinfo(
        &self,
        namespace: &CacheNamespace,
        store_hash: &str,
        requested_compression: Option<CacheCompression>,
        context: &CacheOperationContext,
    ) -> Result<Option<(NarInfo, NarVariant)>, NodError> {
        if store_hash.len() != 32
            || !store_hash
                .bytes()
                .all(|byte| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&byte))
        {
            return Err(ArtifactError::InvalidInput(
                "store path hash must be 32 Nix base32 characters".into(),
            )
            .into());
        }
        let namespace_record = match self.ports.index.get_namespace(namespace).await? {
            Some(record) => record,
            None => return Ok(None),
        };
        let Some(entry) = self
            .ports
            .index
            .get_store_path_by_hash(namespace, store_hash)
            .await?
        else {
            return Ok(None);
        };
        let manifest = entry.manifest;
        manifest.validate(&self.options.limits)?;
        namespace_record.trust.verify_manifest(&manifest)?;
        self.verify_nix_signatures_checked(namespace, &namespace_record.trust, &manifest)
            .await?;
        self.check_closure_complete(
            namespace,
            &namespace_record,
            &manifest.store_path,
            &manifest.references,
        )
        .await?;
        let compression = requested_compression.unwrap_or(namespace_record.default_compression);
        let level = match compression {
            CacheCompression::None => None,
            CacheCompression::Zstd => namespace_record
                .compression_level
                .or(self.options.store_level),
        };
        let existing_variant = self
            .ports
            .index
            .get_variant(namespace, &manifest.nar_hash, compression, level)
            .await?;
        let variant = match existing_variant {
            Some(variant) if self.ports.data.verify_variant(namespace, &variant).await => variant,
            _ => {
                let mut chunk_records = Vec::with_capacity(manifest.chunks.len());
                for chunk in &manifest.chunks {
                    let record = self
                        .ports
                        .index
                        .get_chunk(namespace, &chunk.content_hash)
                        .await?
                        .ok_or_else(|| {
                            NodError::artifact(
                                "cache.missing_chunk",
                                format!("chunk {} is missing from the index", chunk.content_hash),
                            )
                        })?;
                    chunk_records.push(record);
                }
                let variant = self
                    .ports
                    .data
                    .ensure_variant(
                        namespace,
                        namespace_record.chunk_pool,
                        &manifest,
                        &chunk_records,
                        compression,
                        level,
                        &self.options.limits,
                    )
                    .await?;
                variant.validate(&manifest)?;
                let metrics = self.ports.index.metrics(namespace).await?;
                let already_counted = existing_variant.is_some();
                if !already_counted {
                    namespace_record
                        .quota
                        .check_bytes(metrics.used_bytes, variant.file_size)?;
                }
                self.ports
                    .index
                    .put_variant(namespace, &variant, &CacheMetrics::default())
                    .await?;
                variant
            }
        };
        let sigs = self.final_signatures(namespace, &manifest).await?;
        let info = manifest.narinfo(&variant, sigs, &self.options.limits)?;
        let _ = context;
        Ok(Some((info, variant)))
    }

    /// Verifies an upstream narinfo fingerprint against the namespace trust
    /// policy excluding revoked key ids (fail-closed).
    pub async fn verify_upstream_narinfo_trust(
        &self,
        namespace: &CacheNamespace,
        trust: &CacheTrustPolicy,
        info: &NarInfo,
    ) -> Result<(), NodError> {
        if trust.allow_unsigned || !trust.require_nix_signatures || info.ca.is_some() {
            return Ok(());
        }
        let revoked = self.revoked_key_names(namespace).await?;
        let trusted: Vec<String> = trust
            .trusted_nix_keys
            .iter()
            .filter(|key| {
                nod_domain::artifact::parse_nix_public_key(key)
                    .map(|(name, _)| !revoked.contains(&name))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        let fingerprint = info.fingerprint()?;
        if nod_domain::cache::nix::verify_nix_fingerprint(&fingerprint, &info.sigs, &trusted)? {
            Ok(())
        } else {
            Err(ArtifactError::UntrustedNixSignature(format!(
                "no trusted Nix signature for upstream {}",
                info.store_path
            ))
            .into())
        }
    }

    /// Records a served HTTP request in usage metrics/events.
    pub async fn record_served(
        &self,
        namespace: &CacheNamespace,
        bytes: u64,
        hit: bool,
        context: &CacheOperationContext,
    ) -> Result<(), NodError> {
        self.ports
            .index
            .add_metrics(
                namespace,
                &CacheMetrics {
                    requests: 1,
                    bytes_served: bytes,
                    ..Default::default()
                },
            )
            .await?;
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Serve,
            bytes_in: 0,
            bytes_out: bytes,
            bytes_deduplicated: 0,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: 0,
            chunks: 0,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: context.correlation_id.clone(),
            actor: context.label(),
            at: self.now(),
        });
        let _ = hit;
        Ok(())
    }

    /// Verifies manifests, chunks and optionally variants.
    pub async fn verify(&self, request: CacheVerifyRequest) -> Result<CacheVerifyReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = self.verify_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &audit_context,
                    "cache.verify",
                    "verify",
                    if report.ok { "completed" } else { "failed" },
                    format!(
                        "namespace={} manifests={} chunks={} variants={} issues={}",
                        namespace,
                        report.manifests_checked,
                        report.chunks_checked,
                        report.variants_checked,
                        report.issues.len()
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.verify", "verify", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn verify_locked(
        &self,
        request: CacheVerifyRequest,
    ) -> Result<CacheVerifyReport, NodError> {
        let namespace = request.namespace.clone();
        let scan = self
            .scan_namespace(
                &namespace,
                &request.store_paths,
                request.verify_variants,
                false,
                false,
            )
            .await?;
        if !scan.issues.is_empty() {
            self.ports
                .index
                .add_metrics(
                    &namespace,
                    &CacheMetrics {
                        verify_failures: scan.issues.len() as u64,
                        ..Default::default()
                    },
                )
                .await?;
        }
        self.emit_usage(CacheUsageEvent {
            namespace,
            operation: CacheUsageOperation::Verify,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: 0,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: scan.manifests_checked,
            chunks: scan.chunks_checked,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: self.now(),
        });
        Ok(CacheVerifyReport {
            namespace: request.namespace,
            ok: scan.issues.is_empty(),
            manifests_checked: scan.manifests_checked,
            chunks_checked: scan.chunks_checked,
            variants_checked: scan.variants_checked,
            issues: scan.issues,
        })
    }

    async fn scan_namespace(
        &self,
        namespace: &CacheNamespace,
        store_paths: &[String],
        verify_variants: bool,
        check_manifest_objects: bool,
        include_orphans: bool,
    ) -> Result<ScrubScan, NodError> {
        let record = self.require_namespace(namespace).await?;
        let pool = record.chunk_pool;
        let selected_paths: BTreeSet<String> = store_paths.iter().cloned().collect();
        for path in &selected_paths {
            validate_nix_store_path(path)?;
        }
        let entries = self.ports.index.list_manifests(namespace).await?;
        let chunks = self.ports.index.list_chunks(namespace).await?;
        let chunk_map: BTreeMap<ArtifactHash, ChunkRecord> = chunks
            .iter()
            .map(|record| (record.content_hash, record.clone()))
            .collect();
        let variants = self.ports.index.list_variants(namespace).await?;
        let mut scan = ScrubScan::default();
        let mut checked_chunk_hashes = BTreeSet::new();
        let mut index_manifest_hashes = BTreeSet::new();
        for entry in &entries {
            index_manifest_hashes.insert(entry.manifest_hash);
        }
        for entry in entries {
            if !selected_paths.is_empty() && !selected_paths.contains(&entry.manifest.store_path) {
                continue;
            }
            scan.manifests_checked += 1;
            let manifest = &entry.manifest;
            let canonical = match manifest.canonical_bytes() {
                Ok(bytes) => bytes,
                Err(error) => {
                    scan.issues.push(CacheVerifyIssue {
                        store_path: Some(manifest.store_path.clone()),
                        chunk_hash: None,
                        kind: "bad_manifest".into(),
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            if ArtifactHash::of_bytes(&canonical) != entry.manifest_hash {
                scan.issues.push(CacheVerifyIssue {
                    store_path: Some(manifest.store_path.clone()),
                    chunk_hash: None,
                    kind: "bad_manifest".into(),
                    detail: "manifest canonical hash mismatch".into(),
                });
            }
            if let Err(error) = manifest.validate(&self.options.limits) {
                scan.issues.push(CacheVerifyIssue {
                    store_path: Some(manifest.store_path.clone()),
                    chunk_hash: None,
                    kind: "bad_manifest".into(),
                    detail: error.to_string(),
                });
            }
            if manifest.manifest_sig.is_some() {
                if let Err(error) = manifest.verify_signature() {
                    scan.issues.push(CacheVerifyIssue {
                        store_path: Some(manifest.store_path.clone()),
                        chunk_hash: None,
                        kind: "bad_manifest".into(),
                        detail: error.to_string(),
                    });
                }
            }
            if check_manifest_objects {
                match self
                    .ports
                    .storage
                    .get_manifest_object(
                        namespace,
                        &entry.manifest_hash,
                        self.options.limits.max_manifest_bytes as u64,
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(error) => scan.issues.push(CacheVerifyIssue {
                        store_path: Some(manifest.store_path.clone()),
                        chunk_hash: None,
                        kind: "bad_manifest_object".into(),
                        detail: error.to_string(),
                    }),
                }
            }
            let mut records = Vec::new();
            for chunk in &manifest.chunks {
                let already_checked = !checked_chunk_hashes.insert(chunk.content_hash);
                let Some(chunk_record) = chunk_map.get(&chunk.content_hash).cloned() else {
                    scan.issues.push(CacheVerifyIssue {
                        store_path: Some(manifest.store_path.clone()),
                        chunk_hash: Some(chunk.content_hash),
                        kind: "missing_chunk".into(),
                        detail: "chunk metadata missing".into(),
                    });
                    continue;
                };
                if !already_checked {
                    for encoding in &chunk_record.encodings {
                        if let Err(error) = self
                            .ports
                            .data
                            .verify_chunk(namespace, pool, &chunk_record, encoding)
                            .await
                        {
                            scan.issues.push(CacheVerifyIssue {
                                store_path: Some(manifest.store_path.clone()),
                                chunk_hash: Some(chunk.content_hash),
                                kind: "chunk_verify".into(),
                                detail: error.to_string(),
                            });
                        }
                    }
                }
                records.push(chunk_record);
            }
            if !records.is_empty() {
                scan.issues.extend(
                    self.ports
                        .data
                        .verify_manifest(namespace, pool, manifest, &records)
                        .await,
                );
            }
        }
        if verify_variants {
            for variant in &variants {
                scan.variants_checked += 1;
                if !self.ports.data.verify_variant(namespace, variant).await {
                    scan.issues.push(CacheVerifyIssue {
                        store_path: None,
                        chunk_hash: None,
                        kind: "bad_variant".into(),
                        detail: format!("variant {} failed verification", variant.key()),
                    });
                }
            }
        }
        scan.chunks_checked = checked_chunk_hashes.len() as u64;
        if include_orphans {
            let conflicts = self.ports.index.list_conflicts(namespace).await?;
            let mut known_manifests = index_manifest_hashes.clone();
            for conflict in &conflicts {
                known_manifests.insert(conflict.existing_manifest_hash);
                if let Some(hash) = conflict.incoming_manifest_hash {
                    known_manifests.insert(hash);
                }
            }
            let stored_manifests = self.ports.storage.list_manifest_objects(namespace).await?;
            for hash in stored_manifests {
                if !known_manifests.contains(&hash) {
                    scan.orphan_manifest_hashes.push(hash);
                }
            }
            let stored_chunks = self
                .ports
                .storage
                .scan_chunks(namespace, pool, &self.options.limits)
                .await?;
            let uploads = self.ports.index.list_uploads(namespace).await?;
            let mut protected: BTreeSet<ArtifactHash> = BTreeSet::new();
            for upload in &uploads {
                for hash in &upload.staged_chunks {
                    protected.insert(*hash);
                }
            }
            for chunk in stored_chunks {
                if !chunk_map.contains_key(&chunk.content_hash)
                    && !protected.contains(&chunk.content_hash)
                {
                    scan.orphan_chunk_records.push(chunk);
                }
            }
        }
        Ok(scan)
    }

    /// Non-destructive scrub: verifies manifests, chunks, variants and
    /// object/index consistency and records metrics/events/audit.
    pub async fn scrub(&self, request: CacheScrubRequest) -> Result<CacheScrubReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = async {
            let scan = self
                .scan_namespace(
                    &namespace,
                    &request.store_paths,
                    request.verify_variants,
                    true,
                    true,
                )
                .await?;
            let delta = CacheMetrics {
                scrub_runs: 1,
                scrub_issues: scan.issues.len() as u64,
                ..Default::default()
            };
            self.ports.index.add_metrics(&namespace, &delta).await?;
            self.emit_usage(CacheUsageEvent {
                namespace: namespace.clone(),
                operation: CacheUsageOperation::Scrub,
                bytes_in: 0,
                bytes_out: 0,
                bytes_deduplicated: 0,
                bytes_reclaimed: 0,
                requests: 1,
                manifests: scan.manifests_checked,
                chunks: scan.chunks_checked,
                chunks_written: 0,
                chunks_deduplicated: 0,
                correlation_id: request.context.correlation_id.clone(),
                actor: request.context.label(),
                at: self.now(),
            });
            self.emit_event(Event::CacheScrubCompleted {
                namespace: namespace.to_string(),
                ok: scan.issues.is_empty(),
                manifests_checked: scan.manifests_checked,
                chunks_checked: scan.chunks_checked,
                variants_checked: scan.variants_checked,
                issues: scan.issues.len() as u64,
            });
            Ok(CacheScrubReport {
                namespace: namespace.clone(),
                ok: scan.issues.is_empty(),
                manifests_checked: scan.manifests_checked,
                chunks_checked: scan.chunks_checked,
                variants_checked: scan.variants_checked,
                orphan_manifest_objects: scan.orphan_manifest_hashes.len() as u64,
                orphan_chunk_objects: scan.orphan_chunk_records.len() as u64,
                issues: scan.issues,
            })
        }
        .await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &audit_context,
                    "cache.scrub",
                    "scrub",
                    if report.ok { "completed" } else { "issues" },
                    format!(
                        "namespace={} manifests={} chunks={} variants={} issues={} orphans={}/{}",
                        namespace,
                        report.manifests_checked,
                        report.chunks_checked,
                        report.variants_checked,
                        report.issues.len(),
                        report.orphan_manifest_objects,
                        report.orphan_chunk_objects
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.scrub", "scrub", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    /// Policy-gated repair/self-heal: rewrites missing manifest objects from
    /// the embedded index, removes corrupt variants, deletes orphan objects,
    /// quarantines corrupt chunk objects and marks unrecoverable paths
    /// unavailable with tombstones.
    pub async fn repair(&self, request: CacheRepairRequest) -> Result<CacheRepairReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = self.repair_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &audit_context,
                    "cache.repair",
                    "repair",
                    if report.dry_run { "planned" } else { "completed" },
                    format!(
                        "namespace={} dry_run={} issues={} manifests_repaired={} variants_removed={} quarantined={} deleted={} unavailable={} bytes={}",
                        namespace,
                        report.dry_run,
                        report.issues.len(),
                        report.repaired_manifests,
                        report.removed_variants,
                        report.quarantined_objects,
                        report.deleted_objects,
                        report.unavailable_paths.len(),
                        report.bytes_reclaimed
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.repair", "repair", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn repair_locked(
        &self,
        request: CacheRepairRequest,
    ) -> Result<CacheRepairReport, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        let pool = record.chunk_pool;
        let scan = self
            .scan_namespace(
                &namespace,
                &request.store_paths,
                request.verify_variants,
                true,
                true,
            )
            .await?;
        let initial_issues = scan.issues.clone();
        let entries = self.ports.index.list_manifests(&namespace).await?;
        let variants = self.ports.index.list_variants(&namespace).await?;
        let chunk_map: BTreeMap<ArtifactHash, ChunkRecord> = self
            .ports
            .index
            .list_chunks(&namespace)
            .await?
            .into_iter()
            .map(|record| (record.content_hash, record))
            .collect();

        // Plan manifest rewrites from the embedded index.
        let mut rewrite_hashes: Vec<ArtifactHash> = Vec::new();
        for entry in &entries {
            if !request.store_paths.is_empty()
                && !request.store_paths.contains(&entry.manifest.store_path)
            {
                continue;
            }
            let object_ok = self
                .ports
                .storage
                .get_manifest_object(
                    &namespace,
                    &entry.manifest_hash,
                    self.options.limits.max_manifest_bytes as u64,
                )
                .await
                .is_ok();
            if object_ok {
                continue;
            }
            if let Ok(bytes) = entry.manifest.canonical_bytes() {
                if ArtifactHash::of_bytes(&bytes) == entry.manifest_hash {
                    rewrite_hashes.push(entry.manifest_hash);
                }
            }
        }
        let rewrite_set: BTreeSet<ArtifactHash> = rewrite_hashes.iter().copied().collect();

        let mut bad_variants: Vec<NarVariant> = Vec::new();
        if request.verify_variants {
            for variant in &variants {
                if !self.ports.data.verify_variant(&namespace, variant).await {
                    bad_variants.push(variant.clone());
                }
            }
        }

        let mut unavailable: BTreeSet<String> = BTreeSet::new();
        let mut affected_chunk_hashes: BTreeSet<ArtifactHash> = BTreeSet::new();
        for issue in &initial_issues {
            match issue.kind.as_str() {
                "bad_variant" => {}
                "bad_manifest_object" => {
                    if let (Some(path), Some(entry)) = (
                        issue.store_path.as_deref(),
                        entries.iter().find(|entry| {
                            Some(entry.manifest.store_path.as_str()) == issue.store_path.as_deref()
                        }),
                    ) {
                        if !rewrite_set.contains(&entry.manifest_hash) {
                            unavailable.insert(path.to_string());
                        }
                    }
                }
                _ => {
                    if let Some(path) = &issue.store_path {
                        unavailable.insert(path.clone());
                    }
                    if let Some(hash) = issue.chunk_hash {
                        affected_chunk_hashes.insert(hash);
                    }
                }
            }
        }
        // Corrupt encodings for affected chunk records.
        let mut corrupt_encodings: Vec<ChunkEncoding> = Vec::new();
        for hash in &affected_chunk_hashes {
            if let Some(record) = chunk_map.get(hash) {
                for encoding in &record.encodings {
                    if self
                        .ports
                        .data
                        .verify_chunk(&namespace, pool, record, encoding)
                        .await
                        .is_err()
                    {
                        corrupt_encodings.push(encoding.clone());
                    }
                }
            }
        }

        if request.dry_run {
            let planned_deleted = scan.orphan_manifest_hashes.len() as u64
                + if pool == ChunkPoolMode::Isolated {
                    scan.orphan_chunk_records
                        .iter()
                        .map(|record| record.encodings.len() as u64)
                        .sum::<u64>()
                } else {
                    0
                };
            let bytes_reclaimed = bad_variants
                .iter()
                .map(|variant| variant.file_size)
                .chain(
                    corrupt_encodings
                        .iter()
                        .map(|encoding| encoding.encoded_len),
                )
                .chain(
                    scan.orphan_chunk_records
                        .iter()
                        .map(ChunkRecord::stored_bytes),
                )
                .fold(0u64, u64::saturating_add);
            return Ok(CacheRepairReport {
                namespace: namespace.clone(),
                ok: initial_issues.is_empty(),
                dry_run: true,
                manifests_checked: scan.manifests_checked,
                chunks_checked: scan.chunks_checked,
                variants_checked: scan.variants_checked,
                issues: initial_issues,
                repaired_manifests: rewrite_hashes.len() as u64,
                removed_variants: bad_variants.len() as u64,
                quarantined_objects: corrupt_encodings.len() as u64,
                deleted_objects: planned_deleted,
                unavailable_paths: unavailable.into_iter().collect(),
                bytes_reclaimed,
            });
        }

        let mut repaired_manifests = 0u64;
        let mut removed_variants = 0u64;
        let mut quarantined_objects = 0u64;
        let mut deleted_objects = 0u64;
        let mut bytes_reclaimed = 0u64;

        // Rewrite missing/corrupt manifest objects from verified index bytes.
        for entry in &entries {
            if !rewrite_set.contains(&entry.manifest_hash) {
                continue;
            }
            let canonical = entry.manifest.canonical_bytes().map_err(NodError::from)?;
            let _ = self
                .ports
                .storage
                .remove_manifest_object(&namespace, &entry.manifest_hash)
                .await;
            match self
                .ports
                .storage
                .put_manifest_object(&namespace, &entry.manifest_hash, &canonical)
                .await
            {
                Ok(()) => repaired_manifests += 1,
                Err(_) => {
                    unavailable.insert(entry.manifest.store_path.clone());
                }
            }
        }

        // Remove corrupt/missing variants and index metadata; regenerate lazily.
        for variant in bad_variants {
            if let Ok(removed) = self.ports.data.remove_variant(&namespace, &variant).await {
                if removed {
                    bytes_reclaimed = bytes_reclaimed.saturating_add(variant.file_size);
                }
            }
            if self
                .ports
                .index
                .remove_variant(&namespace, &variant)
                .await
                .unwrap_or(false)
            {
                removed_variants += 1;
            }
        }

        // Remove orphan manifest objects (never conflict/quarantined evidence).
        for hash in &scan.orphan_manifest_hashes {
            if self
                .ports
                .storage
                .remove_manifest_object(&namespace, hash)
                .await
                .unwrap_or(false)
            {
                deleted_objects += 1;
            }
        }

        // Remove orphan valid chunk objects in isolated pools.
        if pool == ChunkPoolMode::Isolated {
            for record in &scan.orphan_chunk_records {
                for encoding in &record.encodings {
                    if self
                        .ports
                        .storage
                        .remove_encoded_chunk(&namespace, pool, encoding)
                        .await
                        .unwrap_or(false)
                    {
                        deleted_objects += 1;
                        bytes_reclaimed = bytes_reclaimed.saturating_add(encoding.encoded_len);
                    }
                }
            }
        }

        // Quarantine/delete corrupt chunk encoding objects for affected chunks.
        for encoding in &corrupt_encodings {
            if self
                .ports
                .storage
                .remove_encoded_chunk(&namespace, pool, encoding)
                .await
                .unwrap_or(false)
            {
                quarantined_objects += 1;
                bytes_reclaimed = bytes_reclaimed.saturating_add(encoding.encoded_len);
            }
        }

        // Mark unrecoverable paths unavailable through atomic delete+tombstone.
        let unavailable_list: Vec<String> = unavailable.iter().cloned().collect();
        if !unavailable_list.is_empty() {
            let deleted = self
                .delete_locked(CacheDeleteRequest {
                    namespace: namespace.clone(),
                    store_paths: unavailable_list.clone(),
                    delete_namespace: false,
                    reason: "scrub_repair".into(),
                    context: request.context.clone(),
                })
                .await?;
            bytes_reclaimed = bytes_reclaimed.saturating_add(deleted.bytes_reclaimed);
            deleted_objects = deleted_objects.saturating_add(deleted.physical_objects_deleted);
        }

        let final_scan = self
            .scan_namespace(
                &namespace,
                &request.store_paths,
                request.verify_variants,
                true,
                false,
            )
            .await?;
        let actions = repaired_manifests
            .saturating_add(removed_variants)
            .saturating_add(quarantined_objects)
            .saturating_add(deleted_objects);
        let delta = CacheMetrics {
            scrub_runs: 1,
            scrub_issues: initial_issues.len() as u64,
            scrub_repairs: actions,
            scrub_quarantined: quarantined_objects,
            bytes_reclaimed,
            ..Default::default()
        };
        self.ports.index.add_metrics(&namespace, &delta).await?;
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Repair,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: 0,
            bytes_reclaimed,
            requests: 1,
            manifests: repaired_manifests,
            chunks: quarantined_objects,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: self.now(),
        });
        self.emit_event(Event::CacheRepairCompleted {
            namespace: namespace.to_string(),
            dry_run: false,
            issues: initial_issues.len() as u64,
            repaired_manifests,
            removed_variants,
            quarantined_objects,
            unavailable_paths: unavailable_list.len() as u64,
            bytes_reclaimed,
        });
        Ok(CacheRepairReport {
            namespace,
            ok: final_scan.issues.is_empty(),
            dry_run: false,
            manifests_checked: scan.manifests_checked,
            chunks_checked: scan.chunks_checked,
            variants_checked: scan.variants_checked,
            issues: initial_issues,
            repaired_manifests,
            removed_variants,
            quarantined_objects,
            deleted_objects,
            unavailable_paths: unavailable_list,
            bytes_reclaimed,
        })
    }

    async fn build_gc_plan(
        &self,
        namespace: &CacheNamespace,
        record: &CacheNamespaceRecord,
        grace_secs: u64,
        now: Timestamp,
    ) -> Result<CacheGcPlan, NodError> {
        let manifests = self.ports.index.list_manifests(namespace).await?;
        let pins = self.ports.index.list_pins(namespace).await?;
        let uploads = self.ports.index.list_uploads(namespace).await?;
        let chunks = self.ports.index.list_chunks(namespace).await?;
        let variants = self.ports.index.list_variants(namespace).await?;
        let by_path: BTreeMap<&str, &StoredManifestEntry> = manifests
            .iter()
            .map(|entry| (entry.manifest.store_path.as_str(), entry))
            .collect();
        let mut marked: BTreeMap<String, CacheGcRetained> = BTreeMap::new();
        let mut missing_references = Vec::new();
        let mut protected_chunks: BTreeSet<ArtifactHash> = BTreeSet::new();
        for txn in &uploads {
            if txn.is_expired(now) || txn.state == UploadState::Failed {
                continue;
            }
            for hash in &txn.staged_chunks {
                protected_chunks.insert(*hash);
            }
        }
        // Mark pinned paths and closures.
        let mut queue: Vec<(String, bool, Option<Uuid>)> = Vec::new();
        for pin in &pins {
            if pin.is_expired(now) {
                continue;
            }
            queue.push((pin.store_path.clone(), pin.closure, Some(pin.id)));
        }
        while let Some((path, closure, pin_id)) = queue.pop() {
            let Some(entry) = by_path.get(path.as_str()) else {
                if let Some(pin_id) = pin_id {
                    let _ = pin_id;
                }
                missing_references.push(CacheGcMissingReference {
                    from: path.clone(),
                    missing: path.clone(),
                });
                continue;
            };
            let reason = if pin_id.is_some() { "pin" } else { "closure" };
            let existing = marked.get_mut(&path);
            if let Some(existing) = existing {
                if let Some(pin_id) = pin_id {
                    if !existing.pin_ids.contains(&pin_id) {
                        existing.pin_ids.push(pin_id);
                    }
                }
                if closure || existing.reason == "closure" {
                    // Closure traversal already happened or will happen below.
                    continue;
                }
            }
            let mut pin_ids = Vec::new();
            if let Some(pin_id) = pin_id {
                pin_ids.push(pin_id);
            }
            marked.insert(
                path.clone(),
                CacheGcRetained {
                    store_path: entry.manifest.store_path.clone(),
                    manifest_hash: entry.manifest_hash,
                    reason: reason.to_string(),
                    pin_ids,
                },
            );
            if closure {
                for reference in &entry.manifest.references {
                    if reference != &entry.manifest.store_path {
                        if !by_path.contains_key(reference.as_str()) {
                            missing_references.push(CacheGcMissingReference {
                                from: entry.manifest.store_path.clone(),
                                missing: reference.clone(),
                            });
                        } else {
                            queue.push((reference.clone(), true, None));
                        }
                    }
                }
            }
        }
        let grace_delta = chrono::Duration::seconds(i64::try_from(grace_secs).unwrap_or(i64::MAX));
        let grace_until = now - grace_delta;
        let mut collectable_manifests = Vec::new();
        for entry in &manifests {
            if let Some(marked_entry) = marked.get_mut(&entry.manifest.store_path) {
                // Ensure closure references are retained if the marked path
                // is retained via closure? Already traversed.
                let _ = marked_entry;
                continue;
            }
            if grace_secs > 0 && entry.committed_at > grace_until {
                marked.insert(
                    entry.manifest.store_path.clone(),
                    CacheGcRetained {
                        store_path: entry.manifest.store_path.clone(),
                        manifest_hash: entry.manifest_hash,
                        reason: "grace".into(),
                        pin_ids: Vec::new(),
                    },
                );
                continue;
            }
            collectable_manifests.push(CacheGcManifestCandidate {
                store_path: entry.manifest.store_path.clone(),
                manifest_hash: entry.manifest_hash,
                nar_size: entry.manifest.nar_size,
                manifest_bytes: entry.manifest_bytes,
            });
        }
        let mut kept_chunks: BTreeSet<ArtifactHash> = protected_chunks;
        for kept in marked.values() {
            if let Some(entry) = by_path.get(kept.store_path.as_str()) {
                for chunk in &entry.manifest.chunks {
                    kept_chunks.insert(chunk.content_hash);
                }
            }
        }
        let mut collectable_chunks = Vec::new();
        for chunk in &chunks {
            if kept_chunks.contains(&chunk.content_hash) {
                continue;
            }
            collectable_chunks.push(CacheGcChunkCandidate {
                content_hash: chunk.content_hash,
                encoded_hashes: chunk
                    .encodings
                    .iter()
                    .map(|encoding| encoding.encoded_hash)
                    .collect(),
                bytes_reclaimable: chunk.stored_bytes(),
            });
        }
        // Variants are always lower retention priority than base chunks and
        // are regenerated lazily on demand.
        let collectable_variants: Vec<CacheGcVariantCandidate> = variants
            .iter()
            .map(|variant| CacheGcVariantCandidate {
                key: variant.key(),
                url: variant.url.clone(),
                bytes_reclaimable: variant.file_size,
            })
            .collect();
        let bytes_reclaimable = collectable_manifests
            .iter()
            .map(|candidate| candidate.manifest_bytes)
            .chain(
                collectable_chunks
                    .iter()
                    .map(|candidate| candidate.bytes_reclaimable),
            )
            .chain(
                collectable_variants
                    .iter()
                    .map(|candidate| candidate.bytes_reclaimable),
            )
            .fold(0u64, u64::saturating_add);
        let _ = record;
        let retained: Vec<CacheGcRetained> = marked.into_values().collect();
        Ok(CacheGcPlan {
            namespace: namespace.clone(),
            dry_run: false,
            created_at: now,
            grace_until,
            retained,
            manifests: collectable_manifests,
            chunks: collectable_chunks,
            variants: collectable_variants,
            missing_references,
            bytes_reclaimable,
        })
    }

    /// Plans and optionally executes closure-aware GC.
    pub async fn gc(&self, request: CacheGcRequest) -> Result<CacheGcReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let context = request.context.clone();
        let result = self.gc_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &context,
                    "cache.gc",
                    "gc",
                    if report.plan.dry_run {
                        "planned"
                    } else {
                        "completed"
                    },
                    format!(
                        "namespace={} dry_run={} manifests={} chunks={} variants={} bytes={}",
                        namespace,
                        report.plan.dry_run,
                        report.manifests_removed,
                        report.chunks_removed,
                        report.variants_removed,
                        report.bytes_reclaimed
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&context, "cache.gc", "gc", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn gc_locked(&self, request: CacheGcRequest) -> Result<CacheGcReport, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        let now = self.now();
        let grace_secs = request.grace_secs.unwrap_or(self.options.gc_grace_secs);
        let mut plan = self
            .build_gc_plan(&namespace, &record, grace_secs, now)
            .await?;
        plan.dry_run = request.dry_run;
        if request.dry_run {
            self.emit_usage(CacheUsageEvent {
                namespace: namespace.clone(),
                operation: CacheUsageOperation::Gc,
                bytes_in: 0,
                bytes_out: 0,
                bytes_deduplicated: 0,
                bytes_reclaimed: 0,
                requests: 1,
                manifests: plan.manifests.len() as u64,
                chunks: plan.chunks.len() as u64,
                chunks_written: 0,
                chunks_deduplicated: 0,
                correlation_id: request.context.correlation_id.clone(),
                actor: request.context.label(),
                at: now,
            });
            return Ok(CacheGcReport {
                plan,
                executed: false,
                manifests_removed: 0,
                chunks_removed: 0,
                physical_objects_deleted: 0,
                variants_removed: 0,
                bytes_reclaimed: 0,
            });
        }
        let outcome = self
            .ports
            .index
            .commit_gc(CacheGcCommitRequest {
                namespace: namespace.clone(),
                plan: plan.clone(),
                at: now,
            })
            .await?;
        let pool = record.chunk_pool;
        let mut deletion_errors = Vec::new();
        let mut physical_deleted = 0u64;
        for hash in &outcome.manifest_objects {
            match self
                .ports
                .storage
                .remove_manifest_object(&namespace, hash)
                .await
            {
                Ok(true) => physical_deleted += 1,
                Ok(false) => {}
                Err(error) => deletion_errors.push(error.to_string()),
            }
        }
        for encoding in &outcome.physical_encodings {
            match self
                .ports
                .storage
                .remove_encoded_chunk(&namespace, pool, encoding)
                .await
            {
                Ok(true) => physical_deleted += 1,
                Ok(false) => {}
                Err(error) => deletion_errors.push(error.to_string()),
            }
        }
        for variant in &outcome.variants_removed {
            match self.ports.data.remove_variant(&namespace, variant).await {
                Ok(true) => physical_deleted += 1,
                Ok(false) => {}
                Err(error) => deletion_errors.push(error.to_string()),
            }
        }
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Gc,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: 0,
            bytes_reclaimed: outcome.bytes_reclaimed,
            requests: 1,
            manifests: outcome.manifests_removed,
            chunks: outcome.chunks_removed,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: now,
        });
        self.emit_event(Event::CacheGcFinished {
            namespace: namespace.to_string(),
            dry_run: false,
            manifests_removed: outcome.manifests_removed,
            chunks_removed: outcome.chunks_removed,
            bytes_reclaimed: outcome.bytes_reclaimed,
        });
        if !deletion_errors.is_empty() {
            return Err(NodError::artifact(
                "cache.gc_cleanup",
                format!(
                    "metadata committed but {} physical deletion(s) failed: {}",
                    deletion_errors.len(),
                    deletion_errors.join("; ")
                ),
            ));
        }
        Ok(CacheGcReport {
            plan,
            executed: true,
            manifests_removed: outcome.manifests_removed,
            chunks_removed: outcome.chunks_removed,
            physical_objects_deleted: physical_deleted,
            variants_removed: outcome.variants_removed.len() as u64,
            bytes_reclaimed: outcome.bytes_reclaimed,
        })
    }

    /// Creates a pin/lease for a cached store path.
    pub async fn pin(&self, request: CachePinRequest) -> Result<CachePinReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = self.pin_locked(request).await;
        match &result {
            Ok(report) => {
                let first = report.pins.first();
                let detail = format!(
                    "namespace={} path_hash={} pins={}",
                    namespace,
                    first
                        .and_then(|pin| store_path_hash(&pin.store_path).ok())
                        .unwrap_or("unknown"),
                    report.pins.len()
                );
                self.record_audit(
                    &audit_context,
                    "cache.pin",
                    "pin",
                    "completed",
                    detail,
                    started,
                )
                .await
                .ok();
                if let Some(pin) = first {
                    self.emit_event(Event::CachePinChanged {
                        namespace: namespace.to_string(),
                        store_path_hash: store_path_hash(&pin.store_path)
                            .unwrap_or("unknown")
                            .to_string(),
                        pinned: true,
                    });
                }
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.pin", "pin", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn pin_locked(&self, request: CachePinRequest) -> Result<CachePinReport, NodError> {
        let namespace = request.namespace.clone();
        let _record = self.require_namespace(&namespace).await?;
        validate_nix_store_path(&request.store_path)?;
        if self
            .ports
            .index
            .get_store_path(&namespace, &request.store_path)
            .await?
            .is_none()
        {
            return Err(ArtifactError::NotFound(format!(
                "store path {} is not present in namespace {namespace}",
                request.store_path
            ))
            .into());
        }
        let now = self.now();
        let expires_at = match request.ttl_secs {
            Some(ttl) => {
                if ttl == 0 {
                    return Err(ArtifactError::InvalidInput(
                        "pin ttl_secs must be greater than zero".into(),
                    )
                    .into());
                }
                Some(now + chrono::Duration::seconds(i64::try_from(ttl).unwrap_or(i64::MAX)))
            }
            None => None,
        };
        let owner = request
            .owner
            .or_else(|| request.context.label())
            .unwrap_or_else(|| "local".to_string());
        let pin = CachePin {
            id: Uuid::new_v4(),
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            closure: request.closure,
            owner,
            kind: request.kind,
            created_at: now,
            expires_at,
            correlation_id: request.context.correlation_id.clone(),
        };
        pin.validate()?;
        self.ports.index.create_pin(&pin).await?;
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Pin,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: 0,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: 0,
            chunks: 0,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: now,
        });
        Ok(CachePinReport {
            namespace,
            pins: vec![pin],
            removed: 0,
        })
    }

    /// Removes pins by id, store path and/or owner.
    pub async fn unpin(&self, request: CacheUnpinRequest) -> Result<CachePinReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = self.unpin_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &audit_context,
                    "cache.unpin",
                    "unpin",
                    "completed",
                    format!("namespace={} removed={}", namespace, report.removed),
                    started,
                )
                .await
                .ok();
                for pin in &report.pins {
                    self.emit_event(Event::CachePinChanged {
                        namespace: namespace.to_string(),
                        store_path_hash: store_path_hash(&pin.store_path)
                            .unwrap_or("unknown")
                            .to_string(),
                        pinned: false,
                    });
                }
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.unpin", "unpin", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn unpin_locked(&self, request: CacheUnpinRequest) -> Result<CachePinReport, NodError> {
        let namespace = request.namespace.clone();
        let _record = self.require_namespace(&namespace).await?;
        if request.ids.is_empty() && request.store_path.is_none() && request.owner.is_none() {
            return Err(ArtifactError::InvalidInput(
                "unpin requires at least one pin id, store_path or owner".into(),
            )
            .into());
        }
        if let Some(path) = &request.store_path {
            validate_nix_store_path(path)?;
        }
        let pins = self.ports.index.list_pins(&namespace).await?;
        let mut removed = Vec::new();
        for pin in pins {
            let id_match = request.ids.contains(&pin.id);
            let path_match = request
                .store_path
                .as_deref()
                .is_some_and(|path| path == pin.store_path);
            let owner_match = request
                .owner
                .as_deref()
                .is_some_and(|owner| owner == pin.owner);
            let matches = if !request.ids.is_empty()
                && request.store_path.is_none()
                && request.owner.is_none()
            {
                id_match
            } else if !request.ids.is_empty() && id_match {
                true
            } else if (path_match || owner_match)
                && (request.store_path.is_some() || request.owner.is_some())
            {
                let mut ok = true;
                if request.store_path.is_some() {
                    ok &= path_match;
                }
                if request.owner.is_some() {
                    ok &= owner_match;
                }
                if !request.ids.is_empty() {
                    ok &= id_match;
                }
                ok
            } else {
                false
            };
            if matches {
                if let Some(removed_pin) = self.ports.index.delete_pin(&namespace, pin.id).await? {
                    removed.push(removed_pin);
                }
            }
        }
        for _pin in &removed {
            self.emit_usage(CacheUsageEvent {
                namespace: namespace.clone(),
                operation: CacheUsageOperation::Unpin,
                bytes_in: 0,
                bytes_out: 0,
                bytes_deduplicated: 0,
                bytes_reclaimed: 0,
                requests: 1,
                manifests: 0,
                chunks: 0,
                chunks_written: 0,
                chunks_deduplicated: 0,
                correlation_id: request.context.correlation_id.clone(),
                actor: request.context.label(),
                at: self.now(),
            });
        }
        Ok(CachePinReport {
            namespace,
            removed: removed.len() as u64,
            pins: removed,
        })
    }

    /// Exports namespace metadata and objects to a directory.
    pub async fn export(&self, request: CacheExportRequest) -> Result<CacheExportReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = self.export_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &audit_context,
                    "cache.export",
                    "export",
                    "completed",
                    format!(
                        "namespace={} manifests={} chunks={} variants={} bytes={}",
                        namespace, report.manifests, report.chunks, report.variants, report.bytes
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&audit_context, "cache.export", "export", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn export_locked(
        &self,
        request: CacheExportRequest,
    ) -> Result<CacheExportReport, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        let manifests = self.ports.index.list_manifests(&namespace).await?;
        let chunks = self.ports.index.list_chunks(&namespace).await?;
        let variants = self.ports.index.list_variants(&namespace).await?;
        let pins = self.ports.index.list_pins(&namespace).await?;
        let conflicts = self.ports.index.list_conflicts(&namespace).await?;
        let tombstones = self.ports.index.list_tombstones(&namespace).await?;
        let metrics = self.ports.index.metrics(&namespace).await?;
        let now = self.now();
        let document = CacheExportDocument {
            version: 1,
            exported_at: now,
            namespace: record.clone(),
            manifests: manifests
                .iter()
                .map(|entry| CacheExportManifest {
                    manifest: entry.manifest.clone(),
                    manifest_hash: entry.manifest_hash,
                    manifest_bytes: entry.manifest_bytes,
                    committed_at: entry.committed_at,
                })
                .collect(),
            chunks: chunks.clone(),
            variants: variants.clone(),
            pins: pins.clone(),
            conflicts,
            tombstones,
            metrics,
        };
        let document_bytes = serde_json::to_vec_pretty(&document).map_err(|error| {
            NodError::artifact(
                "cache.export",
                format!("cannot serialize export metadata: {error}"),
            )
        })?;
        let manifest_hashes: Vec<ArtifactHash> =
            manifests.iter().map(|entry| entry.manifest_hash).collect();
        let chunk_encodings: Vec<ChunkEncoding> = chunks
            .iter()
            .flat_map(|chunk| chunk.encodings.iter().cloned())
            .collect();
        let outcome = self
            .ports
            .data
            .export_objects(CacheBackupExport {
                namespace: namespace.clone(),
                chunk_pool: record.chunk_pool,
                destination: request.destination.clone(),
                document: document_bytes,
                manifest_hashes,
                chunk_encodings,
                variants: variants.clone(),
            })
            .await?;
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Export,
            bytes_in: 0,
            bytes_out: outcome.bytes,
            bytes_deduplicated: 0,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: outcome.manifests,
            chunks: outcome.chunks,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: now,
        });
        Ok(CacheExportReport {
            namespace,
            destination: request.destination.display().to_string(),
            manifests: outcome.manifests,
            chunks: outcome.chunks,
            variants: outcome.variants,
            bytes: outcome.bytes,
        })
    }

    /// Deletes store paths or an entire namespace with tombstones.
    pub async fn delete(&self, request: CacheDeleteRequest) -> Result<CacheDeleteReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let context = request.context.clone();
        let result = self.delete_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &context,
                    "cache.delete",
                    "delete",
                    "completed",
                    format!(
                        "namespace={} namespace_deleted={} paths={} manifests={} chunks={} bytes={}",
                        namespace,
                        report.namespace_deleted,
                        report.paths_deleted.len(),
                        report.manifests_removed,
                        report.chunks_removed,
                        report.bytes_reclaimed
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(&context, "cache.delete", "delete", error, started)
                    .await;
                Err(error.clone())
            }
        }
    }

    async fn delete_locked(
        &self,
        request: CacheDeleteRequest,
    ) -> Result<CacheDeleteReport, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        if !request.delete_namespace && request.store_paths.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "delete requires store paths or delete_namespace".into(),
            )
            .into());
        }
        for path in &request.store_paths {
            validate_nix_store_path(path)?;
        }
        let now = self.now();
        let mut tombstones = Vec::new();
        if request.delete_namespace {
            tombstones.push(CacheTombstone {
                id: Uuid::new_v4(),
                namespace: namespace.clone(),
                store_path: None,
                manifest_hash: None,
                reason: request.reason.clone(),
                deleted_at: now,
                correlation_id: request.context.correlation_id.clone(),
            });
        } else {
            for path in &request.store_paths {
                let manifest_hash = self
                    .ports
                    .index
                    .get_store_path(&namespace, path)
                    .await?
                    .map(|entry| entry.manifest_hash);
                tombstones.push(CacheTombstone {
                    id: Uuid::new_v4(),
                    namespace: namespace.clone(),
                    store_path: Some(path.clone()),
                    manifest_hash,
                    reason: request.reason.clone(),
                    deleted_at: now,
                    correlation_id: request.context.correlation_id.clone(),
                });
            }
        }
        for tombstone in &tombstones {
            tombstone.validate()?;
        }
        let tombstone_ids: Vec<Uuid> = tombstones.iter().map(|entry| entry.id).collect();
        let outcome = self
            .ports
            .index
            .commit_delete(CacheDeleteCommitRequest {
                namespace: namespace.clone(),
                delete_namespace: request.delete_namespace,
                store_paths: request.store_paths.clone(),
                tombstones,
                at: now,
            })
            .await?;
        let pool = record.chunk_pool;
        for hash in &outcome.manifest_objects {
            let _ = self
                .ports
                .storage
                .remove_manifest_object(&namespace, hash)
                .await;
        }
        for encoding in &outcome.physical_encodings {
            let _ = self
                .ports
                .storage
                .remove_encoded_chunk(&namespace, pool, encoding)
                .await;
        }
        for variant in &outcome.variants_removed {
            let _ = self.ports.data.remove_variant(&namespace, variant).await;
        }
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Delete,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: 0,
            bytes_reclaimed: outcome.bytes_reclaimed,
            requests: 1,
            manifests: outcome.manifests_removed,
            chunks: outcome.chunks_removed,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: now,
        });
        self.emit_event(Event::CacheDataDeleted {
            namespace: namespace.to_string(),
            namespace_deleted: outcome.namespace_deleted,
            manifests_removed: outcome.manifests_removed,
            chunks_removed: outcome.chunks_removed,
            bytes_reclaimed: outcome.bytes_reclaimed,
        });
        Ok(CacheDeleteReport {
            namespace,
            namespace_deleted: outcome.namespace_deleted,
            paths_deleted: outcome.paths_deleted,
            manifests_removed: outcome.manifests_removed,
            chunks_removed: outcome.chunks_removed,
            physical_objects_deleted: outcome.physical_encodings.len() as u64,
            bytes_reclaimed: outcome.bytes_reclaimed,
            tombstones: tombstone_ids,
        })
    }

    /// Rebuilds metadata for a namespace from stored manifest objects and
    /// chunk objects.
    pub async fn rebuild_index(
        &self,
        request: CacheRebuildRequest,
    ) -> Result<CacheRebuildReport, NodError> {
        let started = Instant::now();
        let namespace = request.namespace.clone();
        let audit_context = request.context.clone();
        let _guard = self.lock_namespace(&namespace).await;
        let result = self.rebuild_index_locked(request).await;
        match &result {
            Ok(report) => {
                self.record_audit(
                    &audit_context,
                    "cache.rebuild",
                    "rebuild_index",
                    "completed",
                    format!(
                        "namespace={} manifests={} chunks={} invalid={} reset={}",
                        namespace,
                        report.manifests_recovered,
                        report.chunks_recovered,
                        report.invalid_objects,
                        report.reset
                    ),
                    started,
                )
                .await
                .ok();
                Ok(report.clone())
            }
            Err(error) => {
                self.audit_failure(
                    &audit_context,
                    "cache.rebuild",
                    "rebuild_index",
                    error,
                    started,
                )
                .await;
                Err(error.clone())
            }
        }
    }

    async fn rebuild_index_locked(
        &self,
        request: CacheRebuildRequest,
    ) -> Result<CacheRebuildReport, NodError> {
        let namespace = request.namespace.clone();
        let record = self.require_namespace(&namespace).await?;
        let manifest_hashes = self.ports.storage.list_manifest_objects(&namespace).await?;
        let mut recovered: BTreeMap<String, StoredManifestEntry> = BTreeMap::new();
        let mut invalid_objects = 0u64;
        for manifest_hash in manifest_hashes {
            let bytes = match self
                .ports
                .storage
                .get_manifest_object(
                    &namespace,
                    &manifest_hash,
                    self.options.limits.max_manifest_bytes as u64,
                )
                .await
            {
                Ok(bytes) => bytes,
                Err(_) => {
                    invalid_objects += 1;
                    continue;
                }
            };
            if ArtifactHash::of_bytes(&bytes) != manifest_hash {
                invalid_objects += 1;
                continue;
            }
            let manifest = match CacheManifest::parse_canonical(
                &bytes,
                self.options.limits.max_manifest_bytes,
            ) {
                Ok(manifest) => manifest,
                Err(_) => {
                    invalid_objects += 1;
                    continue;
                }
            };
            if manifest.namespace != namespace || manifest.validate(&self.options.limits).is_err() {
                invalid_objects += 1;
                continue;
            }
            if manifest.manifest_sig.is_some() && manifest.verify_signature().is_err() {
                invalid_objects += 1;
                continue;
            }
            let entry = StoredManifestEntry {
                committed_at: manifest.created_at,
                manifest,
                manifest_hash,
                manifest_bytes: bytes.len() as u64,
            };
            let replace = recovered
                .get(&entry.manifest.store_path)
                .map(|existing| {
                    existing.committed_at < entry.committed_at
                        || (existing.committed_at == entry.committed_at
                            && existing.manifest_hash > entry.manifest_hash)
                })
                .unwrap_or(true);
            if replace {
                recovered.insert(entry.manifest.store_path.clone(), entry);
            }
        }
        let chunks = self
            .ports
            .storage
            .scan_chunks(&namespace, record.chunk_pool, &self.options.limits)
            .await?;
        let manifests: Vec<StoredManifestEntry> = recovered.into_values().collect();
        let outcome = self
            .ports
            .index
            .rebuild_index(CacheIndexRebuild {
                namespace: namespace.clone(),
                reset: request.reset,
                manifests,
                chunks,
            })
            .await?;
        self.emit_usage(CacheUsageEvent {
            namespace: namespace.clone(),
            operation: CacheUsageOperation::Rebuild,
            bytes_in: 0,
            bytes_out: 0,
            bytes_deduplicated: 0,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: outcome.manifests_recovered,
            chunks: outcome.chunks_recovered,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: request.context.correlation_id.clone(),
            actor: request.context.label(),
            at: self.now(),
        });
        Ok(CacheRebuildReport {
            namespace,
            manifests_recovered: outcome.manifests_recovered,
            chunks_recovered: outcome.chunks_recovered,
            invalid_objects,
            reset: request.reset,
        })
    }

    /// Pushes one Nix store path (or its closure) from the local Nix store
    /// into the cache using the NAR export port.
    pub async fn push_nix_store(
        &self,
        request: CacheNixPushRequest,
    ) -> Result<Vec<CachePushOutcome>, NodError> {
        let nix_export = self.ports.nix_export.clone().ok_or_else(|| {
            NodError::artifact(
                "cache.nix_unavailable",
                "no Nix NAR export adapter is bound",
            )
        })?;
        validate_nix_store_path(&request.root)?;
        self.require_namespace(&request.namespace).await?;
        let mut paths = nix_export
            .query_paths(&request.root, request.closure)
            .await?;
        for metadata in &paths {
            metadata.validate()?;
        }
        paths = order_closure_paths(paths, &request.root)?;
        let mut outcomes = Vec::with_capacity(paths.len());
        for metadata in paths {
            let temp = self.ports.storage.create_temp_file("cache-push").await?;
            let result: Result<CachePushOutcome, NodError> = async {
                nix_export
                    .export_nar(&metadata, &temp, &self.options.limits)
                    .await?;
                let push = CachePushRequest {
                    namespace: request.namespace.clone(),
                    store_path: metadata.store_path.clone(),
                    nar_path: temp.clone(),
                    source_compression: CacheCompression::None,
                    source_file_hash: Some(metadata.nar_hash),
                    source_file_size: Some(metadata.nar_size),
                    expected_nar_hash: Some(metadata.nar_hash),
                    expected_nar_size: Some(metadata.nar_size),
                    references: metadata.references.clone(),
                    deriver: metadata.deriver.clone(),
                    ca: metadata.ca.clone(),
                    sigs: metadata.signatures.clone(),
                    provenance: CacheProvenance {
                        builder_node_id: self.node_signer.as_ref().map(|key| key.node_id()),
                        builder: Some("nix".into()),
                        derivation: metadata.deriver.clone(),
                        inputs_hash: None,
                        built_at: None,
                        source: Some("nix".into()),
                        metadata: BTreeMap::new(),
                    },
                    context: request.context.clone(),
                };
                self.push_nar(push).await
            }
            .await;
            let _ = self.ports.storage.remove_temp_file(&temp).await;
            outcomes.push(result?);
        }
        Ok(outcomes)
    }

    /// Cleans expired upload transactions and stale temporary/staging files.
    pub async fn cleanup_expired(&self) -> Result<Vec<UploadTransaction>, NodError> {
        let now = self.now();
        let expired = self.ports.index.cleanup_expired_uploads(now).await?;
        self.ports.storage.cleanup_tmp().await?;
        Ok(expired)
    }
}

fn order_closure_paths(
    mut paths: Vec<StorePathMetadata>,
    root: &str,
) -> Result<Vec<StorePathMetadata>, NodError> {
    if paths.is_empty() {
        return Err(
            ArtifactError::ClosureIncomplete("Nix store query returned no paths".into()).into(),
        );
    }
    let by_path: BTreeMap<String, StorePathMetadata> = paths
        .iter()
        .map(|entry| (entry.store_path.clone(), entry.clone()))
        .collect();
    if !by_path.contains_key(root) {
        return Err(ArtifactError::ClosureIncomplete(format!(
            "root {root} is missing from closure metadata"
        ))
        .into());
    }
    let mut remaining: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in &paths {
        let mut count = 0usize;
        for reference in &entry.references {
            if reference == &entry.store_path {
                continue;
            }
            if by_path.contains_key(reference) {
                count += 1;
                dependents
                    .entry(reference.clone())
                    .or_default()
                    .push(entry.store_path.clone());
            }
        }
        remaining.insert(entry.store_path.clone(), count);
    }
    let mut ready: BTreeSet<String> = remaining
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(path, _)| path.clone())
        .collect();
    let mut ordered = Vec::with_capacity(paths.len());
    while let Some(path) = ready.iter().next().cloned() {
        ready.remove(&path);
        if let Some(entry) = by_path.get(&path) {
            ordered.push(entry.clone());
        }
        if let Some(children) = dependents.get(&path) {
            for child in children {
                if let Some(count) = remaining.get_mut(child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }
    if ordered.len() != paths.len() {
        for entry in &paths {
            if !ordered
                .iter()
                .any(|item| item.store_path == entry.store_path)
            {
                ordered.push(entry.clone());
            }
        }
    }
    paths.clear();
    Ok(ordered)
}
