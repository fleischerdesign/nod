//! Store-path pull/serve requests, reports, publication records and ports'
//! value objects.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactHash;
use crate::identity::NodeId;
use crate::store_path::closure::{validate_source_ticket, StoreClosureBinding};
use crate::store_path::error::StorePathError;
use crate::store_path::limits::{StorePathLimits, StoreTransferLimits};
use crate::store_path::manifest::{
    validate_label, NarChunk, StorePathManifest, StorePathManifestHeader, StorePathMetadata,
};
use crate::store_path::path::{validate_nix_store_path, NixSha256};
use crate::store_path::scope::StorePathScope;
use crate::time::Timestamp;

/// One ordered source for pulling a closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathSource {
    /// Expected source node id (pinned; must match the ticket/handshake).
    pub node_id: NodeId,
    /// Public Iroh endpoint ticket (public node id and addressing metadata,
    /// not a secret or credential).
    pub ticket: String,
}

impl StorePathSource {
    /// Validates node id and ticket syntax.
    pub fn validate(&self) -> Result<(), StorePathError> {
        validate_source_ticket(&self.ticket)?;
        Ok(())
    }
}

/// Client pull request for one pinned closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosurePullRequest {
    /// Ordered sources (duplicate nodes removed keeping the first entry).
    pub sources: Vec<StorePathSource>,
    /// Root store path to materialize (its full reference closure is pulled).
    pub root: String,
    /// Optional pinned closure digest; verified against the fetched closure.
    #[serde(default)]
    pub closure_digest: Option<ArtifactHash>,
    /// Optional idempotency key for replay/conflict semantics.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

impl StoreClosurePullRequest {
    /// Validates request fields, source bounds and idempotency key.
    pub fn validate(&self, limits: &StoreTransferLimits) -> Result<(), StorePathError> {
        limits.validate()?;
        validate_nix_store_path(&self.root)?;
        if self.sources.is_empty() {
            return Err(StorePathError::Invalid(
                "pull requires at least one source".into(),
            ));
        }
        if self.sources.len() > limits.max_sources {
            return Err(StorePathError::Limit(format!(
                "pull has {} sources, maximum is {}",
                self.sources.len(),
                limits.max_sources
            )));
        }
        for source in &self.sources {
            source.validate()?;
        }
        if let Some(key) = &self.idempotency_key {
            validate_idempotency_key(key)?;
        }
        Ok(())
    }

    /// Ordered sources with duplicate node ids removed (first wins).
    pub fn normalized_sources(&self) -> Vec<StorePathSource> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::with_capacity(self.sources.len());
        for source in &self.sources {
            if seen.insert(source.node_id) {
                out.push(source.clone());
            }
        }
        out
    }

    /// Deterministic request digest used for journal replay/conflict checks.
    pub fn request_digest(&self) -> Result<ArtifactHash, StorePathError> {
        let bytes = crate::canonical::canonical_json(self)
            .map_err(|error| StorePathError::Invalid(error.to_string()))?;
        Ok(ArtifactHash::of_bytes(&bytes))
    }
}

/// Validates an idempotency key (bounded control-free token without
/// whitespace or path separators).
pub fn validate_idempotency_key(key: &str) -> Result<(), StorePathError> {
    if key.is_empty()
        || key.len() > 256
        || key.trim() != key
        || key.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, '/' | '\\' | '|')
        })
    {
        return Err(StorePathError::Invalid(
            "idempotency key must be 1..=256 control-free token characters without `|`".into(),
        ));
    }
    Ok(())
}

/// Operator-facing result of pulling one store closure (never includes
/// tickets or secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePullReport {
    /// Root store path materialized.
    pub root: String,
    /// Verified deterministic closure digest.
    pub closure_digest: ArtifactHash,
    /// Last serving source node, when known.
    #[serde(default)]
    pub source_node_id: Option<NodeId>,
    /// Total paths in the closure.
    pub paths_total: u64,
    /// Paths missing locally before the pull.
    pub paths_missing: u64,
    /// Paths imported during the pull.
    pub paths_imported: u64,
    /// Paths already present and valid locally.
    pub paths_already_present: u64,
    /// Raw NAR bytes for missing paths.
    pub bytes_missing: u64,
    /// Raw bytes downloaded from sources during the pull.
    pub bytes_downloaded: u64,
    /// Chunks downloaded from sources.
    pub chunks_downloaded: u64,
    /// Chunks reused from local staging.
    pub chunks_reused: u64,
    /// Persistent GC root link created for the root path.
    #[serde(default)]
    pub gc_root: Option<String>,
    /// Whether a recorded idempotent result was returned.
    #[serde(default)]
    pub idempotent_replay: bool,
}

/// Summary of one local closure scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureSummary {
    /// Root store path of the closure.
    pub root: String,
    /// Deterministic closure digest.
    pub closure_digest: ArtifactHash,
    /// Number of paths in the closure.
    pub path_count: u64,
    /// Total raw NAR bytes across the closure.
    pub total_nar_bytes: u64,
}

/// One served closure root returned by `store_serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServedStoreClosure {
    /// Root store path published for serving.
    pub root: String,
    /// Deterministic closure digest.
    pub closure_digest: ArtifactHash,
    /// Number of paths in the closure.
    pub path_count: u64,
    /// Total raw NAR bytes across the closure.
    pub total_nar_bytes: u64,
    /// Node id signing served pages/manifests.
    pub signer_node_id: NodeId,
}

/// Result of `store_serve` publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreServeOutput {
    /// Published closure roots.
    pub roots: Vec<ServedStoreClosure>,
    /// Local public Iroh endpoint ticket (public node id and addressing
    /// metadata; never a private key or credential), when a transport is
    /// attached.
    #[serde(default)]
    pub source_ticket: Option<String>,
}

/// Persisted root publication registration in `published.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PublishedRoot {
    /// Root store path.
    pub root: String,
    /// Closure digest this publication pins.
    pub closure_digest: ArtifactHash,
    /// Number of paths in the closure.
    pub path_count: u64,
    /// Total raw NAR bytes across the closure.
    pub total_nar_bytes: u64,
    /// Owner label (bounded token: operation/campaign/host identity).
    pub owner: String,
    /// Optional expiry; `None` is a static/operator publication.
    #[serde(default)]
    pub expires_at: Option<Timestamp>,
}

impl PublishedRoot {
    /// Validates fields and owner bounds.
    pub fn validate(&self) -> Result<(), StorePathError> {
        validate_nix_store_path(&self.root)?;
        if self.path_count == 0 {
            return Err(StorePathError::Invalid(
                "published root path_count must be greater than zero".into(),
            ));
        }
        if self.total_nar_bytes == 0 {
            return Err(StorePathError::Invalid(
                "published root total_nar_bytes must be greater than zero".into(),
            ));
        }
        validate_label("published root owner", &self.owner)?;
        Ok(())
    }

    /// Whether the publication expired at `now` (fail-closed at exact expiry).
    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at.is_some_and(|expires_at| now >= expires_at)
    }
}

/// Closure binding inside a core-scope manifest request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StorePathManifestRequest {
    /// Request id echoed in response messages.
    pub request_id: String,
    /// Authorization scope (core requires closure binding).
    pub scope: StorePathScope,
    /// Requested store path.
    pub store_path: String,
    /// Optional expected NAR hash to detect stale source metadata.
    #[serde(default)]
    pub expected_nar_hash: Option<NixSha256>,
    /// Published root/closure binding (required for core scope).
    #[serde(default)]
    pub closure_binding: Option<StoreClosureBinding>,
    /// Optional derivation store path hint (used by cache build-through
    /// policy; ignored for core without authorization).
    #[serde(default)]
    pub deriver_hint: Option<String>,
}

impl StorePathManifestRequest {
    /// Validates request fields and scope binding rules.
    pub fn validate(&self) -> Result<(), StorePathError> {
        validate_label("request_id", &self.request_id)?;
        self.scope.validate()?;
        validate_nix_store_path(&self.store_path)?;
        match &self.scope {
            StorePathScope::Core => {
                let binding = self.closure_binding.as_ref().ok_or_else(|| {
                    StorePathError::Invalid(
                        "core manifest request requires a published closure binding".into(),
                    )
                })?;
                binding.validate()?;
            }
            StorePathScope::Cache { .. } => {
                if let Some(binding) = &self.closure_binding {
                    binding.validate()?;
                }
            }
        }
        if let Some(hint) = &self.deriver_hint {
            crate::cache::keys::validate_derivation_path(hint)
                .map_err(|error| StorePathError::Invalid(error.to_string()))?;
        }
        Ok(())
    }
}

/// Client chunk stream request for an authorized manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StorePathChunkRequest {
    /// Request id echoed in chunk data/error messages.
    pub request_id: String,
    /// Authorization scope.
    pub scope: StorePathScope,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized canonical manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Requested chunk indices; empty requests all chunks.
    #[serde(default)]
    pub chunks: Vec<u32>,
}

impl StorePathChunkRequest {
    /// Validates request fields and chunk index bounds.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        validate_label("request_id", &self.request_id)?;
        self.scope.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if self.chunks.len() > limits.max_chunk_request_entries {
            return Err(StorePathError::Limit(format!(
                "chunk request has {} indices, maximum is {}",
                self.chunks.len(),
                limits.max_chunk_request_entries
            )));
        }
        let mut seen = std::collections::BTreeSet::new();
        for index in &self.chunks {
            if !seen.insert(*index) {
                return Err(StorePathError::Chunk(
                    "chunk request contains duplicate indices".into(),
                ));
            }
        }
        Ok(())
    }
}

/// One verified raw chunk in a peer stream (raw bytes; protocol messages
/// base64-encode them separately).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathChunkData {
    /// Request id.
    pub request_id: String,
    /// Authorization scope.
    pub scope: StorePathScope,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Chunk index in the manifest.
    pub chunk_index: u32,
    /// Raw BLAKE3 chunk content hash.
    pub content_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
    /// Raw chunk bytes.
    pub data: Vec<u8>,
}

impl StorePathChunkData {
    /// Validates the chunk payload against the wire limits and hash/length.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        validate_label("request_id", &self.request_id)?;
        self.scope.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if self.raw_len == 0 || self.raw_len > limits.normalized_chunk_bytes() {
            return Err(StorePathError::Chunk(format!(
                "chunk raw_len {} is outside 1..={}",
                self.raw_len,
                limits.normalized_chunk_bytes()
            )));
        }
        if self.data.len() as u64 != self.raw_len {
            return Err(StorePathError::HashMismatch {
                expected: format!("{} bytes", self.raw_len),
                actual: format!("{} bytes", self.data.len()),
            });
        }
        let actual = ArtifactHash::of_bytes(&self.data);
        if actual != self.content_hash {
            return Err(StorePathError::HashMismatch {
                expected: self.content_hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(())
    }

    /// Validates this chunk against its expected manifest descriptor.
    pub fn validate_descriptor(
        &self,
        expected: &NarChunk,
        index: u32,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError> {
        self.validate(limits)?;
        if self.chunk_index != index {
            return Err(StorePathError::Chunk(format!(
                "chunk index {} does not match requested index {index}",
                self.chunk_index
            )));
        }
        if self.content_hash != expected.content_hash || self.raw_len != expected.raw_len {
            return Err(StorePathError::HashMismatch {
                expected: format!("{} / {} bytes", expected.content_hash, expected.raw_len),
                actual: format!("{} / {} bytes", self.content_hash, self.raw_len),
            });
        }
        Ok(())
    }
}

/// Kind of temporary GC-root lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StorePathLeaseKind {
    /// Source-side export/serve lease.
    Export,
    /// Target-side imported-path pin held until persistent root.
    Import,
}

/// Temporary GC-root lease handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathGcLease {
    /// Stable lease id.
    pub lease_id: String,
    /// Lease kind.
    pub kind: StorePathLeaseKind,
    /// Leased store paths with their root link paths.
    pub entries: Vec<StorePathGcLeaseEntry>,
}

/// One leased store path and its temporary GC-root link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathGcLeaseEntry {
    /// Leased store path.
    pub store_path: String,
    /// Temporary root link path owned by the lease directory.
    pub root_link: String,
}

/// Verified raw NAR export summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedNar {
    /// SHA-256 of the raw NAR.
    pub nar_hash: NixSha256,
    /// Raw NAR byte length.
    pub nar_size: u64,
}

/// Result of importing one path NAR/manifest into the local store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathImportOutcome {
    /// Imported store path.
    pub store_path: String,
    /// Whether the path was already present with matching metadata.
    pub already_present: bool,
    /// Persistent/temporary GC root link when registered by the adapter.
    pub gc_root: Option<String>,
}

/// Local presence classification against expected closure metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorePathValidity {
    /// Present and valid with matching NAR hash/size metadata.
    Valid,
    /// Missing or invalid locally.
    Missing,
    /// Present but invalid locally.
    Invalid,
    /// Present and valid locally with a different NAR hash/size.
    Conflict,
}

/// One chunk requirement passed to staging acquisition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathStageChunkNeed {
    /// Raw content hash (BLAKE3-256).
    pub content_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
}

/// Active staging operation lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathStageLease {
    /// Operation/lease id.
    pub id: String,
    /// Scope key (`core` or cache namespace scope).
    pub scope: String,
    /// Lease expiry.
    pub expires_at: Timestamp,
    /// Chunks already present in staging and claimed by this operation.
    pub available_chunks: Vec<ArtifactHash>,
    /// Bytes reserved for chunks not yet staged.
    pub reserved_bytes: u64,
}

/// Result of releasing a successful staging operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorePathStageRelease {
    /// Chunks removed because only this imported path referenced them.
    pub chunks_reclaimed: u64,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
    /// Remaining staged bytes across all operations.
    pub remaining_used_bytes: u64,
}

/// Staging runtime snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathStageStats {
    /// Configured hard byte quota.
    pub max_bytes: u64,
    /// Optional filesystem percentage cap applied on top of bytes.
    pub max_disk_percent: Option<u8>,
    /// Effective hard quota after applying the percentage cap.
    pub effective_max_bytes: u64,
    /// Staged bytes currently on disk.
    pub used_bytes: u64,
    /// Bytes reserved for missing chunks of in-flight operations.
    pub reserved_bytes: u64,
    /// Distinct staged raw chunks.
    pub chunks: u64,
    /// Active staging operations.
    pub active_operations: u64,
    /// Maximum concurrent staging transfers allowed.
    pub max_concurrent_transfers: u32,
    /// Staging entry TTL in seconds.
    pub ttl_secs: u64,
    /// Periodic cleanup interval in seconds.
    pub cleanup_interval_secs: u64,
}

/// Kind of cross-process store-path lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StorePathLockKind {
    /// Same-root pull/publication serialization lock.
    Root,
    /// Per-path local check/import/manifest publication lock.
    Path,
}

/// Streamed manifest bytes helper used by ports/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedManifest {
    /// Header fields.
    pub header: StorePathManifestHeader,
    /// Chunk descriptor pages received.
    pub pages: Vec<crate::store_path::manifest::StorePathManifestChunkPage>,
    /// Reconstructed and verified manifest.
    pub manifest: StorePathManifest,
}

/// Validates a manifest against current local store metadata. Used by
/// services before signing/serving. Deriver is provenance metadata and is not
/// compared against the optional local Nix store DB value.
pub fn manifest_metadata_matches(
    manifest: &StorePathManifest,
    metadata: &StorePathMetadata,
) -> Result<(), StorePathError> {
    if manifest.store_path != metadata.store_path
        || manifest.nar_hash != metadata.nar_hash
        || manifest.nar_size != metadata.nar_size
        || manifest.references != metadata.references
        || manifest.ca != metadata.ca
    {
        return Err(StorePathError::ManifestStale(
            "local store metadata no longer matches the manifest".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeKeypair;
    use crate::store_path::closure::StoreClosureBinding;
    use crate::store_path::limits::StorePathLimits;
    use crate::store_path::request::StorePathManifestRequest;

    fn node(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    #[test]
    fn pull_request_validates_sources_key_and_deduplicates() {
        let limits = StoreTransferLimits::default();
        let source = StorePathSource {
            node_id: node(1).node_id(),
            ticket: "nod-iroh:v1:abc".into(),
        };
        let request = StoreClosurePullRequest {
            sources: vec![source.clone(), source.clone()],
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: None,
            idempotency_key: Some("gitops-deploy:host:abc".into()),
        };
        request.validate(&limits).unwrap();
        assert_eq!(request.normalized_sources().len(), 1);
        assert_eq!(request.normalized_sources()[0], source);

        let mut bad = request.clone();
        bad.sources.clear();
        assert!(bad.validate(&limits).is_err());
        let mut bad = request.clone();
        bad.idempotency_key = Some("bad key".into());
        assert!(bad.validate(&limits).is_err());
        let mut bad = request;
        bad.root = "/etc/passwd".into();
        assert!(bad.validate(&limits).is_err());
    }

    #[test]
    fn manifest_and_chunk_requests_require_core_binding_and_bounds() {
        let binding = StoreClosureBinding {
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: ArtifactHash::of_bytes(b"digest"),
        };
        let request = StorePathManifestRequest {
            request_id: "req-1".into(),
            scope: StorePathScope::Core,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            expected_nar_hash: None,
            closure_binding: Some(binding.clone()),
            deriver_hint: None,
        };
        request.validate().unwrap();
        let mut bad = request.clone();
        bad.closure_binding = None;
        assert!(bad.validate().is_err());

        let limits = StorePathLimits::default();
        let chunk_request = StorePathChunkRequest {
            request_id: "req-2".into(),
            scope: StorePathScope::Core,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            manifest_hash: ArtifactHash::of_bytes(b"manifest"),
            chunks: vec![1, 0],
        };
        chunk_request.validate(&limits).unwrap();
        let mut bad = chunk_request.clone();
        bad.chunks = vec![0, 0];
        assert!(bad.validate(&limits).is_err());
        let mut bad = chunk_request;
        bad.chunks = (0..65).collect();
        assert!(bad.validate(&limits).is_err());
    }

    #[test]
    fn chunk_data_validation_checks_hash_length_and_descriptor() {
        let limits = StorePathLimits::default();
        let data = b"hello chunk".to_vec();
        let hash = ArtifactHash::of_bytes(&data);
        let chunk = StorePathChunkData {
            request_id: "req".into(),
            scope: StorePathScope::Core,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            manifest_hash: ArtifactHash::of_bytes(b"manifest"),
            chunk_index: 0,
            content_hash: hash,
            raw_len: data.len() as u64,
            data: data.clone(),
        };
        chunk.validate(&limits).unwrap();
        let descriptor = NarChunk {
            content_hash: hash,
            offset: 0,
            raw_len: data.len() as u64,
        };
        chunk.validate_descriptor(&descriptor, 0, &limits).unwrap();
        assert!(chunk.validate_descriptor(&descriptor, 1, &limits).is_err());
        let mut bad = chunk.clone();
        bad.data[0] ^= 1;
        assert!(matches!(
            bad.validate(&limits),
            Err(StorePathError::HashMismatch { .. })
        ));
        let mut bad = chunk;
        bad.raw_len += 1;
        assert!(matches!(
            bad.validate(&limits),
            Err(StorePathError::HashMismatch { .. })
        ));
    }

    #[test]
    fn published_root_and_reports_roundtrip_without_secrets() {
        let root = PublishedRoot {
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: ArtifactHash::of_bytes(b"digest"),
            path_count: 2,
            total_nar_bytes: 100,
            owner: "gitops:target-a".into(),
            expires_at: Some(crate::time::from_unix_secs(100)),
        };
        root.validate().unwrap();
        assert!(!root.is_expired(crate::time::from_unix_secs(99)));
        assert!(root.is_expired(crate::time::from_unix_secs(100)));
        let mut bad = root;
        bad.owner = "bad owner".into();
        assert!(bad.validate().is_err());

        let report = StorePullReport {
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: ArtifactHash::of_bytes(b"digest"),
            source_node_id: Some(node(1).node_id()),
            paths_total: 2,
            paths_missing: 1,
            paths_imported: 1,
            paths_already_present: 1,
            bytes_missing: 10,
            bytes_downloaded: 10,
            chunks_downloaded: 1,
            chunks_reused: 0,
            gc_root: Some("/var/lib/nod/roots/abc.root".into()),
            idempotent_replay: false,
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("ticket"));
        assert_eq!(
            serde_json::from_str::<StorePullReport>(&json).unwrap(),
            report
        );
        let _ = StreamedManifest {
            header: StorePathManifestHeader {
                request_id: "req".into(),
                scope: StorePathScope::Core,
                version: 1,
                store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
                nar_hash: NixSha256::of_bytes(b"nar"),
                nar_size: 1,
                chunking: "fastcdc-v1:64/128/512".into(),
                references: Vec::new(),
                deriver: None,
                ca: None,
                sigs: Vec::new(),
                provenance: Default::default(),
                serving_node_id: node(1).node_id(),
                created_at: crate::time::from_unix_secs(1),
                manifest_hash: ArtifactHash::of_bytes(b"m"),
                signature: None,
                chunk_count: 1,
                tier: None,
            },
            pages: Vec::new(),
            manifest: StorePathManifest {
                version: 1,
                store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
                nar_hash: NixSha256::of_bytes(b"nar"),
                nar_size: 1,
                chunking: "fastcdc-v1:64/128/512".into(),
                chunks: vec![NarChunk {
                    content_hash: ArtifactHash::of_bytes(b"c"),
                    offset: 0,
                    raw_len: 1,
                }],
                references: Vec::new(),
                deriver: None,
                ca: None,
                sigs: Vec::new(),
                provenance: Default::default(),
                serving_node_id: node(1).node_id(),
                signature: None,
                created_at: crate::time::from_unix_secs(1),
            },
        };
    }

    #[test]
    fn manifest_metadata_match_ignores_deriver_provenance() {
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let nar_hash = NixSha256::of_bytes(b"nar");
        let mut metadata = StorePathMetadata {
            store_path: path.into(),
            nar_hash,
            nar_size: 3,
            references: Vec::new(),
            deriver: None,
            ca: None,
            signatures: Vec::new(),
        };
        let mut manifest = StorePathManifest::from_metadata(
            &metadata,
            crate::store_path::ChunkingSpec::default(),
            Vec::new(),
            Default::default(),
            node(1).node_id(),
            crate::time::from_unix_secs(1),
        );
        manifest_metadata_matches(&manifest, &metadata).unwrap();

        // Deriver is provenance only: neither an unknown local deriver nor a
        // different recorded deriver invalidates content metadata equality.
        metadata.deriver = Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-local.drv".into());
        manifest.deriver = Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-manifest.drv".into());
        manifest_metadata_matches(&manifest, &metadata).unwrap();
        metadata.deriver = None;
        manifest_metadata_matches(&manifest, &metadata).unwrap();

        metadata.nar_hash = NixSha256::of_bytes(b"other");
        assert_eq!(
            manifest_metadata_matches(&manifest, &metadata)
                .unwrap_err()
                .code(),
            "store.manifest.stale"
        );
        metadata.nar_hash = nar_hash;
        metadata.nar_size = 4;
        assert_eq!(
            manifest_metadata_matches(&manifest, &metadata)
                .unwrap_err()
                .code(),
            "store.manifest.stale"
        );
        metadata.nar_size = 3;
        metadata.references = vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-other".into()];
        assert_eq!(
            manifest_metadata_matches(&manifest, &metadata)
                .unwrap_err()
                .code(),
            "store.manifest.stale"
        );
        metadata.references.clear();
        metadata.ca =
            Some("fixed:r:sha256:1yrab2k3yya8g4vip5dz8ry61jwbmnpmy3hsfxk03j6883sy0smc".into());
        assert_eq!(
            manifest_metadata_matches(&manifest, &metadata)
                .unwrap_err()
                .code(),
            "store.manifest.stale"
        );
    }
}
