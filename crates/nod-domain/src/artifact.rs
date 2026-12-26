//! Generic opaque content-addressed artifact manifests, chunking and trust.
//!
//! Artifacts are described by a canonical, signed [`ArtifactManifest`]. The
//! manifest is transport-neutral and opaque: hashes are BLAKE3-256 content
//! hashes, chunk descriptors are contiguous and bounded, and no vendor or
//! build-system metadata is interpreted by the core. Secret material is never
//! part of a manifest.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::canonical::{
    canonical_json, canonical_json_without_fields, decode_canonical, JsonLimits,
};
use crate::errors::NodError;
use crate::identity::{NodeId, NodeKeypair, Signature};
use crate::time::{now, Timestamp};

/// Supported artifact manifest format version.
pub const ARTIFACT_MANIFEST_VERSION: u32 = 1;
/// Hard upper bound for one artifact chunk (1 MiB).
pub const MAX_ARTIFACT_CHUNK_BYTES: u64 = 1024 * 1024;
/// Default maximum artifact payload size (8 GiB).
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Default maximum chunk count per manifest.
pub const DEFAULT_MAX_ARTIFACT_CHUNKS: usize = 100_000;
/// Default maximum canonical manifest size (64 MiB).
pub const DEFAULT_MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

const MAX_METADATA_ENTRIES: usize = 64;
const MAX_METADATA_KEY_BYTES: usize = 128;
const MAX_METADATA_VALUE_BYTES: usize = 1024;
const MAX_ARTIFACT_ID_BYTES: usize = 128;

/// Artifact validation, verification and transfer failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ArtifactError {
    /// Malformed input or manifest field.
    #[error("invalid artifact input: {0}")]
    InvalidInput(String),
    /// Manifest exceeds a configured bound.
    #[error("artifact limit exceeded: {0}")]
    LimitExceeded(String),
    /// A content hash is not a valid BLAKE3-256 digest.
    #[error("invalid artifact hash for {field}: {value}")]
    InvalidHash {
        /// Field that carried the hash.
        field: String,
        /// Invalid value.
        value: String,
    },
    /// Manifest signature is missing or invalid.
    #[error("artifact manifest signature invalid: {0}")]
    SignatureInvalid(String),
    /// Serving node is not a configured trusted node.
    #[error("artifact serving node is not trusted: {0}")]
    UntrustedNode(String),
    /// Content hash mismatch.
    #[error("artifact hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Expected hash.
        expected: String,
        /// Actual hash.
        actual: String,
    },
    /// Insufficient free space for the operation.
    #[error("insufficient disk space: need {required} bytes, {available} available")]
    DiskSpace {
        /// Required bytes.
        required: u64,
        /// Available bytes.
        available: u64,
    },
    /// Operation cancelled at a safe point.
    #[error("artifact operation cancelled")]
    Cancelled,
    /// Artifact or blob was not found.
    #[error("artifact not found: {0}")]
    NotFound(String),
    /// Transfer/cache dependency unavailable.
    #[error("artifact service unavailable: {0}")]
    Unavailable(String),
    /// Conflicting idempotency key or state.
    #[error("artifact conflict: {0}")]
    Conflict(String),
    /// Local I/O failure.
    #[error("artifact I/O error: {0}")]
    Io(String),
    /// Error carrying a caller-classified stable machine code.
    #[error("{detail}")]
    Classified {
        /// Stable machine code chosen by the owning subsystem.
        code: &'static str,
        /// Safe failure detail.
        detail: String,
    },
}

impl ArtifactError {
    /// Stable machine code for the error class.
    pub fn code(&self) -> &'static str {
        match self {
            ArtifactError::InvalidInput(_) => "artifact.invalid",
            ArtifactError::LimitExceeded(_) => "artifact.limit",
            ArtifactError::InvalidHash { .. } => "artifact.invalid_hash",
            ArtifactError::SignatureInvalid(_) | ArtifactError::UntrustedNode(_) => {
                "artifact.trust"
            }
            ArtifactError::HashMismatch { .. } => "artifact.hash_mismatch",
            ArtifactError::DiskSpace { .. } => "artifact.disk_space",
            ArtifactError::Cancelled => "artifact.cancelled",
            ArtifactError::NotFound(_) => "artifact.not_found",
            ArtifactError::Unavailable(_) => "artifact.unavailable",
            ArtifactError::Conflict(_) => "artifact.conflict",
            ArtifactError::Io(_) => "artifact.io",
            ArtifactError::Classified { code, .. } => code,
        }
    }
}

impl From<ArtifactError> for NodError {
    fn from(error: ArtifactError) -> Self {
        NodError::artifact(error.code(), error.to_string())
    }
}

/// BLAKE3-256 content hash (32 bytes, lowercase hex encoding).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactHash([u8; 32]);

impl ArtifactHash {
    /// Wraps raw digest bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parses a 64-character lowercase hex digest.
    pub fn parse_hex(value: &str) -> Result<Self, ArtifactError> {
        if value.len() != 64 {
            return Err(ArtifactError::InvalidHash {
                field: "hash".into(),
                value: value.to_string(),
            });
        }
        let mut bytes = [0u8; 32];
        for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
            let high = hex_nibble(pair[0]).ok_or_else(|| ArtifactError::InvalidHash {
                field: "hash".into(),
                value: value.to_string(),
            })?;
            let low = hex_nibble(pair[1]).ok_or_else(|| ArtifactError::InvalidHash {
                field: "hash".into(),
                value: value.to_string(),
            })?;
            bytes[index] = (high << 4) | low;
        }
        Ok(Self(bytes))
    }

    /// Hashes bytes with BLAKE3-256.
    pub fn of_bytes(data: &[u8]) -> Self {
        Self(*blake3::hash(data).as_bytes())
    }

    /// Raw digest bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 64-character lowercase hex digest.
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

impl fmt::Debug for ArtifactHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Display for ArtifactHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for ArtifactHash {
    type Err = ArtifactError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value)
    }
}

impl Serialize for ArtifactHash {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ArtifactHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        ArtifactHash::parse_hex(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for ArtifactHash {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ArtifactHash".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::ArtifactHash").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{64}$",
            "description": "BLAKE3-256 content hash encoded as 64 lowercase hex characters."
        })
    }
}

/// Open validated artifact kind identifier.
///
/// The core understands `generic`; other validated kind ids are carried
/// through manifests and validated by the consuming adapter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ArtifactKind(String);

impl ArtifactKind {
    /// Opaque content-addressed payload.
    pub fn generic() -> Self {
        Self("generic".into())
    }

    /// Parses and validates an open kind id.
    pub fn parse(value: &str) -> Result<Self, ArtifactError> {
        if value.is_empty() || value.trim() != value || value.len() > 64 {
            return Err(ArtifactError::InvalidInput(format!(
                "artifact kind `{value}` must be 1..=64 trimmed characters"
            )));
        }
        if value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(ArtifactError::InvalidInput(format!(
                "artifact kind `{value}` must not contain whitespace or control characters"
            )));
        }
        Ok(Self(value.to_string()))
    }

    /// The kind id text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ArtifactKind {
    fn default() -> Self {
        Self::generic()
    }
}

impl std::fmt::Display for ArtifactKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Effective bounds applied to a manifest and transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactLimits {
    /// Maximum payload size in bytes.
    pub max_blob_bytes: u64,
    /// Maximum bytes per chunk (at most [`MAX_ARTIFACT_CHUNK_BYTES`]).
    pub max_chunk_bytes: u64,
    /// Maximum chunk count.
    pub max_chunks: usize,
    /// Maximum canonical manifest size.
    pub max_manifest_bytes: usize,
    /// Maximum parallel chunk pulls.
    pub max_parallel_pulls: usize,
}

impl Default for ArtifactLimits {
    fn default() -> Self {
        Self {
            max_blob_bytes: DEFAULT_MAX_ARTIFACT_BYTES,
            max_chunk_bytes: MAX_ARTIFACT_CHUNK_BYTES,
            max_chunks: DEFAULT_MAX_ARTIFACT_CHUNKS,
            max_manifest_bytes: DEFAULT_MAX_MANIFEST_BYTES,
            max_parallel_pulls: 4,
        }
    }
}

impl ArtifactLimits {
    /// Clamps the chunk size to the hard protocol bound.
    pub fn normalized_chunk_bytes(&self) -> u64 {
        self.max_chunk_bytes.clamp(1, MAX_ARTIFACT_CHUNK_BYTES)
    }
}

/// One contiguous chunk descriptor in an artifact manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactChunk {
    /// Chunk index.
    pub index: u32,
    /// Byte offset in the payload.
    pub offset: u64,
    /// Byte length of the chunk.
    pub length: u64,
    /// BLAKE3-256 hash of the chunk bytes.
    pub hash: ArtifactHash,
}

impl ArtifactChunk {
    /// Validates one chunk descriptor against structural and size bounds.
    pub fn validate(&self, limits: &ArtifactLimits) -> Result<(), ArtifactError> {
        if self.length == 0 {
            return Err(ArtifactError::InvalidInput(
                "artifact chunk length must be greater than zero".into(),
            ));
        }
        if self.length > limits.normalized_chunk_bytes() {
            return Err(ArtifactError::LimitExceeded(format!(
                "artifact chunk {} exceeds {} bytes",
                self.index,
                limits.normalized_chunk_bytes()
            )));
        }
        Ok(())
    }
}

/// Canonical, signed opaque artifact manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactManifest {
    /// Stable artifact identifier.
    pub artifact_id: String,
    /// Manifest format version (must be [`ARTIFACT_MANIFEST_VERSION`]).
    pub version: u32,
    /// Artifact kind.
    #[serde(default)]
    pub kind: ArtifactKind,
    /// BLAKE3-256 hash of the complete payload.
    pub content_hash: ArtifactHash,
    /// Total payload size in bytes.
    pub size_bytes: u64,
    /// Contiguous chunk descriptors.
    pub chunks: Vec<ArtifactChunk>,
    /// Node identity that signed and serves the manifest.
    pub serving_node_id: NodeId,
    /// Ed25519 signature over the canonical manifest without this field.
    #[serde(default)]
    pub manifest_signature: Option<Signature>,
    /// Creation time.
    pub created_at: Timestamp,
    /// Opaque non-secret metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl ArtifactManifest {
    /// Validates the manifest with default limits.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.validate_with_limits(&ArtifactLimits::default())
    }

    /// Validates structure, bounds and metadata.
    pub fn validate_with_limits(&self, limits: &ArtifactLimits) -> Result<(), ArtifactError> {
        validate_artifact_id(&self.artifact_id)?;
        if self.version != ARTIFACT_MANIFEST_VERSION {
            return Err(ArtifactError::InvalidInput(format!(
                "unsupported artifact manifest version {}",
                self.version
            )));
        }
        if self.size_bytes > limits.max_blob_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "artifact size {} exceeds {} bytes",
                self.size_bytes, limits.max_blob_bytes
            )));
        }
        if self.chunks.len() > limits.max_chunks {
            return Err(ArtifactError::LimitExceeded(format!(
                "artifact has {} chunks, maximum is {}",
                self.chunks.len(),
                limits.max_chunks
            )));
        }
        if self.size_bytes == 0 && !self.chunks.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "empty artifact must not declare chunks".into(),
            ));
        }
        if self.size_bytes > 0 && self.chunks.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "non-empty artifact must declare chunks".into(),
            ));
        }
        let mut offset = 0u64;
        for (index, chunk) in self.chunks.iter().enumerate() {
            if chunk.index as usize != index || chunk.offset != offset {
                return Err(ArtifactError::InvalidInput(
                    "artifact chunks must be contiguous and indexed in order".into(),
                ));
            }
            chunk.validate(limits)?;
            offset = offset
                .checked_add(chunk.length)
                .ok_or_else(|| ArtifactError::LimitExceeded("chunk size overflow".into()))?;
        }
        if offset != self.size_bytes {
            return Err(ArtifactError::InvalidInput(
                "artifact chunk lengths must sum to size_bytes".into(),
            ));
        }
        validate_metadata(&self.metadata)?;
        let encoded_len = serde_json::to_vec(self)
            .map_err(|error| ArtifactError::InvalidInput(error.to_string()))?
            .len();
        if encoded_len > limits.max_manifest_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "manifest size {} exceeds {} bytes",
                encoded_len, limits.max_manifest_bytes
            )));
        }
        Ok(())
    }

    /// Canonical signing bytes: the manifest without `manifest_signature`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, ArtifactError> {
        canonical_json_without_fields(self, &["manifest_signature"])
            .map_err(|error| ArtifactError::InvalidInput(error.to_string()))
    }

    /// Canonical complete manifest bytes (including signature, when present).
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, ArtifactError> {
        canonical_json(self).map_err(|error| ArtifactError::InvalidInput(error.to_string()))
    }

    /// Parses a strict canonical manifest document.
    pub fn parse_canonical(bytes: &[u8], max_bytes: usize) -> Result<Self, ArtifactError> {
        let limits = JsonLimits {
            max_bytes,
            ..JsonLimits::default()
        };
        decode_canonical(bytes, &limits)
            .map_err(|error| ArtifactError::InvalidInput(error.to_string()))
    }

    /// Signs the manifest with the serving node key.
    pub fn sign(&mut self, key: &NodeKeypair) -> Result<(), ArtifactError> {
        if self.serving_node_id != key.node_id() {
            return Err(ArtifactError::SignatureInvalid(
                "serving_node_id does not match the signing key".into(),
            ));
        }
        let bytes = self.signing_bytes()?;
        self.manifest_signature = Some(key.sign(&bytes));
        Ok(())
    }

    /// Verifies the manifest signature against `serving_node_id`.
    pub fn verify_signature(&self) -> Result<(), ArtifactError> {
        let signature = self.manifest_signature.as_ref().ok_or_else(|| {
            ArtifactError::SignatureInvalid("manifest signature is missing".into())
        })?;
        let bytes = self.signing_bytes()?;
        if !self.serving_node_id.verify(&bytes, signature) {
            return Err(ArtifactError::SignatureInvalid(
                "manifest signature does not verify".into(),
            ));
        }
        Ok(())
    }
}

/// Trust configuration used when pulling generic artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactTrustPolicy {
    /// Trusted serving node identities (empty denies all signed pulls).
    pub trusted_nodes: Vec<NodeId>,
    /// Require a valid manifest signature by a trusted node.
    pub require_manifest_signature: bool,
}

impl ArtifactTrustPolicy {
    /// Validates the manifest signature and serving-node trust.
    pub fn verify_manifest(&self, manifest: &ArtifactManifest) -> Result<(), ArtifactError> {
        if manifest.manifest_signature.is_some() {
            manifest.verify_signature()?;
        } else if self.require_manifest_signature {
            return Err(ArtifactError::SignatureInvalid(
                "manifest signature is required".into(),
            ));
        }
        if (self.require_manifest_signature || !self.trusted_nodes.is_empty())
            && (self.trusted_nodes.is_empty()
                || !self.trusted_nodes.contains(&manifest.serving_node_id))
        {
            return Err(ArtifactError::UntrustedNode(
                manifest.serving_node_id.to_hex(),
            ));
        }
        Ok(())
    }
}

/// Progress event emitted by artifact transfers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactProgress {
    /// Phase label (`chunk`, `fetch`, `verify`, ...).
    pub phase: String,
    /// Current chunk index, when chunk-scoped.
    #[serde(default)]
    pub chunk_index: Option<u32>,
    /// Total chunks known for the artifact.
    #[serde(default)]
    pub chunks_total: u32,
    /// Bytes processed so far.
    #[serde(default)]
    pub bytes_done: u64,
    /// Total bytes expected.
    #[serde(default)]
    pub bytes_total: u64,
    /// Optional safe detail.
    #[serde(default)]
    pub message: Option<String>,
}

/// Callback type for artifact progress events.
pub type ArtifactProgressCallback = Arc<dyn Fn(ArtifactProgress) + Send + Sync>;

/// Cooperative cancellation token checked at safe points.
#[derive(Debug, Clone, Default)]
pub struct ArtifactCancellation {
    flag: Arc<AtomicBool>,
}

impl ArtifactCancellation {
    /// Creates a fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation at the next safe point.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Returns `Err(Cancelled)` when cancellation was requested.
    pub fn check(&self) -> Result<(), ArtifactError> {
        if self.is_cancelled() {
            Err(ArtifactError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Transport-neutral source descriptor for pulling an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactSource {
    /// Open transport id (`iroh`, `http`, or a plugin-registered transport).
    pub transport: String,
    /// Transport-specific address (ticket, URL, ...).
    pub address: String,
}

impl ArtifactSource {
    /// Builds a source descriptor with an explicit transport id.
    pub fn new(
        transport: impl Into<String>,
        address: impl Into<String>,
    ) -> Result<Self, ArtifactError> {
        let source = Self {
            transport: transport.into(),
            address: address.into(),
        };
        source.validate()?;
        Ok(source)
    }

    /// Resolves a CLI-style source string and optional explicit transport.
    pub fn resolve(address: &str, transport: Option<&str>) -> Result<Self, ArtifactError> {
        let address = address.trim();
        if address.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "artifact source must not be empty".into(),
            ));
        }
        let transport = match transport {
            Some(value) => normalize_transport(value)?,
            None if address.starts_with("http://") || address.starts_with("https://") => {
                "http".to_string()
            }
            None if let Some((scheme, _)) = address.split_once("://") => {
                normalize_transport(scheme)?
            }
            None => "iroh".to_string(),
        };
        let source = Self {
            transport,
            address: address.to_string(),
        };
        source.validate()?;
        Ok(source)
    }

    /// Validates the source descriptor.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        normalize_transport(&self.transport)?;
        if self.address.trim().is_empty() || self.address.len() > 8192 {
            return Err(ArtifactError::InvalidInput(
                "artifact source address is empty or too long".into(),
            ));
        }
        if self.address.chars().any(char::is_control) {
            return Err(ArtifactError::InvalidInput(
                "artifact source address must not contain control characters".into(),
            ));
        }
        Ok(())
    }
}

fn normalize_transport(value: &str) -> Result<String, ArtifactError> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.len() > 64
        || normalized
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(ArtifactError::InvalidInput(format!(
            "invalid artifact source transport `{value}`"
        )));
    }
    Ok(normalized)
}

/// Chunking summary produced by a content-addressed cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactChunking {
    /// BLAKE3 hash of the complete payload.
    pub content_hash: ArtifactHash,
    /// Total payload size.
    pub size_bytes: u64,
    /// Chunk descriptors in order.
    pub chunks: Vec<ArtifactChunk>,
}

/// Result of fetching one blob into the local cache.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactFetchOutcome {
    /// Whether the blob was downloaded (false when already complete locally).
    pub downloaded: bool,
    /// Payload bytes transferred.
    pub bytes: u64,
}

/// Result of fetching a set of blobs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactFetchReport {
    /// Blobs downloaded.
    pub downloaded: u32,
    /// Blobs already present and skipped.
    pub deduplicated: u32,
    /// Payload bytes transferred.
    pub bytes: u64,
}

/// Operator-facing result of pulling one artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPullReport {
    /// Artifact identifier.
    pub artifact_id: String,
    /// Content hash.
    pub content_hash: ArtifactHash,
    /// Hash of the canonical signed manifest blob.
    pub manifest_hash: ArtifactHash,
    /// Payload size in bytes.
    pub size_bytes: u64,
    /// Total chunks in the manifest.
    pub chunks_total: u32,
    /// Chunks fetched over the network.
    pub chunks_downloaded: u32,
    /// Chunks reused from the local cache.
    pub chunks_deduplicated: u32,
    /// Payload bytes downloaded.
    pub bytes_downloaded: u64,
    /// Whether a recorded idempotent result was returned.
    #[serde(default)]
    pub idempotent_replay: bool,
}

/// One artifact exposed for serving.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServedArtifact {
    /// Artifact identifier.
    pub artifact_id: String,
    /// Content hash.
    pub content_hash: ArtifactHash,
    /// Hash of the canonical signed manifest blob.
    pub manifest_hash: ArtifactHash,
    /// Canonical signed manifest.
    pub manifest: ArtifactManifest,
    /// Payload size in bytes.
    pub size_bytes: u64,
    /// Chunk descriptors.
    pub chunks: Vec<ArtifactChunk>,
    /// Signing/serving node id.
    pub serving_node_id: NodeId,
}

/// Validates an artifact identifier (bounded token without path separators).
pub fn validate_artifact_id(value: &str) -> Result<(), ArtifactError> {
    if value.is_empty() || value.len() > MAX_ARTIFACT_ID_BYTES {
        return Err(ArtifactError::InvalidInput(
            "artifact_id must be 1..=128 characters".into(),
        ));
    }
    if value
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
    {
        return Err(ArtifactError::InvalidInput(
            "artifact_id must not contain whitespace, control characters or path separators".into(),
        ));
    }
    Ok(())
}

fn validate_metadata(metadata: &BTreeMap<String, String>) -> Result<(), ArtifactError> {
    if metadata.len() > MAX_METADATA_ENTRIES {
        return Err(ArtifactError::LimitExceeded(format!(
            "manifest metadata exceeds {MAX_METADATA_ENTRIES} entries"
        )));
    }
    for (key, value) in metadata {
        if key.is_empty() || key.len() > MAX_METADATA_KEY_BYTES {
            return Err(ArtifactError::InvalidInput(
                "manifest metadata key must be 1..=128 characters".into(),
            ));
        }
        if value.len() > MAX_METADATA_VALUE_BYTES {
            return Err(ArtifactError::LimitExceeded(
                "manifest metadata value exceeds 1024 bytes".into(),
            ));
        }
        if key.chars().any(char::is_control) || value.chars().any(char::is_control) {
            return Err(ArtifactError::InvalidInput(
                "manifest metadata must not contain control characters".into(),
            ));
        }
        let lower = key.to_ascii_lowercase();
        if [
            "secret",
            "token",
            "password",
            "passphrase",
            "private_key",
            "credential",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            return Err(ArtifactError::InvalidInput(format!(
                "manifest metadata key `{key}` may carry secret material"
            )));
        }
    }
    Ok(())
}

/// Ensures free disk space meets the required amount.
pub fn ensure_disk_space(required: u64, available: u64) -> Result<(), ArtifactError> {
    if available < required {
        Err(ArtifactError::DiskSpace {
            required,
            available,
        })
    } else {
        Ok(())
    }
}

/// Computes required disk headroom for a payload size.
pub fn required_import_space(size_bytes: u64) -> u64 {
    size_bytes
        .saturating_add(size_bytes / 2)
        .saturating_add(1024 * 1024)
}

/// Creates a manifest from explicit chunk descriptors and content hash.
pub fn manifest_from_chunks(
    artifact_id: impl Into<String>,
    kind: ArtifactKind,
    content_hash: ArtifactHash,
    size_bytes: u64,
    chunks: Vec<ArtifactChunk>,
    serving_node_id: NodeId,
) -> ArtifactManifest {
    ArtifactManifest {
        artifact_id: artifact_id.into(),
        version: ARTIFACT_MANIFEST_VERSION,
        kind,
        content_hash,
        size_bytes,
        chunks,
        serving_node_id,
        manifest_signature: None,
        created_at: now(),
        metadata: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn sample_manifest() -> ArtifactManifest {
        manifest_from_chunks(
            "artifact-1",
            ArtifactKind::generic(),
            ArtifactHash::of_bytes(b"payload"),
            7,
            vec![ArtifactChunk {
                index: 0,
                offset: 0,
                length: 7,
                hash: ArtifactHash::of_bytes(b"payload"),
            }],
            key(1).node_id(),
        )
    }

    #[test]
    fn hash_hex_and_errors_are_stable() {
        let hash = ArtifactHash::of_bytes(b"hello");
        let text = hash.to_hex();
        assert_eq!(text.len(), 64);
        assert_eq!(ArtifactHash::parse_hex(&text).unwrap(), hash);
        assert_eq!(
            ArtifactHash::parse_hex("not-a-hash").unwrap_err().code(),
            "artifact.invalid_hash"
        );
        assert_eq!(ArtifactError::Cancelled.code(), "artifact.cancelled");
        assert_eq!(
            ArtifactError::UntrustedNode("n".into()).code(),
            "artifact.trust"
        );
        assert_eq!(
            ArtifactError::InvalidInput("x".into()).code(),
            "artifact.invalid"
        );
        assert_eq!(
            ArtifactError::NotFound("x".into()).code(),
            "artifact.not_found"
        );
    }

    #[test]
    fn manifest_is_generic_opaque_and_strict() {
        let manifest = sample_manifest();
        manifest.validate().unwrap();
        let bytes = manifest.canonical_bytes().unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("nix"));
        let decoded = ArtifactManifest::parse_canonical(&bytes, 1 << 20).unwrap();
        assert_eq!(decoded, manifest);
        let mut gap = manifest.clone();
        gap.chunks[0].offset = 1;
        assert!(gap.validate().is_err());
        let mut bad_metadata = sample_manifest();
        bad_metadata
            .metadata
            .insert("secret_key".into(), "x".into());
        assert!(matches!(
            bad_metadata.validate(),
            Err(ArtifactError::InvalidInput(_))
        ));
        assert_eq!(
            ArtifactKind::parse("custom.kind").unwrap().as_str(),
            "custom.kind"
        );
        assert!(ArtifactKind::parse("custom kind").is_err());
        let _ = ArtifactKind::default();
    }

    #[test]
    fn trust_policy_requires_trusted_node_and_valid_signature() {
        let mut manifest = sample_manifest();
        let policy = ArtifactTrustPolicy {
            trusted_nodes: vec![manifest.serving_node_id],
            require_manifest_signature: true,
        };
        assert!(matches!(
            policy.verify_manifest(&manifest),
            Err(ArtifactError::SignatureInvalid(_))
        ));
        manifest.sign(&key(1)).unwrap();
        policy.verify_manifest(&manifest).unwrap();
        let mut tampered = manifest.clone();
        tampered.metadata.insert("k".into(), "v".into());
        assert!(matches!(
            policy.verify_manifest(&tampered),
            Err(ArtifactError::SignatureInvalid(_))
        ));
        let untrusted = ArtifactTrustPolicy {
            trusted_nodes: vec![key(2).node_id()],
            require_manifest_signature: true,
        };
        assert!(matches!(
            untrusted.verify_manifest(&manifest),
            Err(ArtifactError::UntrustedNode(_))
        ));
    }

    #[test]
    fn source_and_disk_space_helpers_validate_bounds() {
        let source = ArtifactSource::resolve("https://example.test/cache", None).unwrap();
        assert_eq!(source.transport, "http");
        let source = ArtifactSource::resolve("nod-iroh:v1:ticket", None).unwrap();
        assert_eq!(source.transport, "iroh");
        assert!(ArtifactSource::new("bad transport", "x").is_err());
        assert!(ensure_disk_space(100, 50).is_err());
        ensure_disk_space(100, 100).unwrap();
        assert!(required_import_space(1024) > 1024);
        let _ = from_unix_secs(1_700_000_000);
        let _ = ArtifactLimits::default().normalized_chunk_bytes();
    }
}
