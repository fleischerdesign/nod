//! Namespace-scoped cache model: chunks, NAR manifests, variants, pins,
//! upload transactions, GC plans, quotas, trust policy, provenance and usage
//! accounting.
//!
//! Every object carries its namespace so self-hosted and future hosted
//! deployments share one model. Validation here is pure; adapters implement
//! the I/O ports declared in `ports::cache`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::artifact::{
    parse_nix_public_key, parse_nix_signature, validate_nix_store_path, ArtifactError, ArtifactHash,
};
use crate::cache::build_through::{CacheBuildThroughMetrics, CacheBuildThroughStatus};
use crate::cache::nix::{
    store_path_fingerprint, validate_ca_field, validate_reference_basename, verify_nix_fingerprint,
    NarInfo, NixSha256,
};
use crate::cache::peer::{
    CachePeerCacheStats, CachePeerMetrics, CacheSeedingStatus, CacheStageStats, CacheTier0Status,
};
use crate::canonical::{
    canonical_json, canonical_json_without_fields, decode_canonical, JsonLimits,
};
use crate::identity::{NodeId, NodeKeypair, Signature};
use crate::time::Timestamp;

/// Supported cache manifest format version.
pub const CACHE_MANIFEST_VERSION: u32 = 1;
/// Default namespace used when none is configured.
pub const DEFAULT_CACHE_NAMESPACE: &str = "default";
/// Maximum NAR size accepted by default (8 GiB).
pub const DEFAULT_MAX_NAR_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Default maximum encoded chunk size (1 MiB).
pub const DEFAULT_MAX_CACHE_CHUNK_BYTES: u64 = 1024 * 1024;
/// Default maximum chunks per manifest.
pub const DEFAULT_MAX_CACHE_CHUNKS: usize = 1_000_000;
/// Default maximum canonical manifest size (64 MiB).
pub const DEFAULT_MAX_CACHE_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
/// Default maximum narinfo size.
pub const DEFAULT_MAX_NARINFO_BYTES: usize = 1024 * 1024;
/// Default maximum closure paths per manifest.
pub const DEFAULT_MAX_CACHE_CLOSURE_PATHS: usize = 100_000;

/// Cache validation/configuration bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheLimits {
    /// Maximum raw NAR size in bytes.
    pub max_nar_bytes: u64,
    /// Maximum chunk size in bytes.
    pub max_chunk_bytes: u64,
    /// Maximum chunks per manifest.
    pub max_chunks: usize,
    /// Maximum canonical manifest size in bytes.
    pub max_manifest_bytes: usize,
    /// Maximum narinfo document size in bytes.
    pub max_narinfo_bytes: usize,
    /// Maximum closure paths per manifest.
    pub max_closure_paths: usize,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_nar_bytes: DEFAULT_MAX_NAR_BYTES,
            max_chunk_bytes: DEFAULT_MAX_CACHE_CHUNK_BYTES,
            max_chunks: DEFAULT_MAX_CACHE_CHUNKS,
            max_manifest_bytes: DEFAULT_MAX_CACHE_MANIFEST_BYTES,
            max_narinfo_bytes: DEFAULT_MAX_NARINFO_BYTES,
            max_closure_paths: DEFAULT_MAX_CACHE_CLOSURE_PATHS,
        }
    }
}

impl CacheLimits {
    /// Validates the bound relationships.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.max_nar_bytes == 0
            || self.max_chunk_bytes == 0
            || self.max_chunks == 0
            || self.max_manifest_bytes == 0
            || self.max_narinfo_bytes == 0
            || self.max_closure_paths == 0
        {
            return Err(ArtifactError::InvalidInput(
                "cache limits must all be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Validated cache namespace identifier.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct CacheNamespace(String);

impl CacheNamespace {
    /// Default namespace (`default`).
    pub fn default_namespace() -> Self {
        Self(DEFAULT_CACHE_NAMESPACE.to_string())
    }

    /// Parses and validates a namespace identifier.
    pub fn parse(value: &str) -> Result<Self, ArtifactError> {
        if value.is_empty() || value.len() > 64 || value.trim() != value {
            return Err(ArtifactError::InvalidInput(
                "cache namespace must be 1..=64 trimmed characters".into(),
            ));
        }
        let mut chars = value.chars();
        let Some(first) = chars.next() else {
            return Err(ArtifactError::InvalidInput("empty cache namespace".into()));
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(ArtifactError::InvalidInput(format!(
                "cache namespace `{value}` must start with a lowercase letter or digit"
            )));
        }
        if !chars.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-')
        }) {
            return Err(ArtifactError::InvalidInput(format!(
                "cache namespace `{value}` contains invalid characters"
            )));
        }
        Ok(Self(value.to_string()))
    }

    /// Namespace text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validates the stored value.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        Self::parse(&self.0).map(|_| ())
    }
}

impl Default for CacheNamespace {
    fn default() -> Self {
        Self::default_namespace()
    }
}

impl fmt::Display for CacheNamespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CacheNamespace {
    type Err = ArtifactError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<String> for CacheNamespace {
    type Error = ArtifactError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

/// Supported NAR compression codecs.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CacheCompression {
    /// Uncompressed raw NAR.
    None,
    /// Zstandard frame(s).
    #[default]
    Zstd,
}

impl CacheCompression {
    /// Wire/narinfo label.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheCompression::None => "none",
            CacheCompression::Zstd => "zstd",
        }
    }

    /// Parses `zstd` or `none`.
    pub fn parse(value: &str) -> Result<Self, ArtifactError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "zstd" => Ok(CacheCompression::Zstd),
            "none" => Ok(CacheCompression::None),
            other => Err(ArtifactError::InvalidInput(format!(
                "unsupported cache compression `{other}` (supported: zstd, none)"
            ))),
        }
    }

    /// File extension for a variant/served NAR.
    pub fn extension(self) -> &'static str {
        match self {
            CacheCompression::None => ".nar",
            CacheCompression::Zstd => ".nar.zst",
        }
    }

    /// MIME type for served NAR bytes.
    pub fn content_type(self) -> &'static str {
        match self {
            CacheCompression::None => "application/x-nix-nar",
            CacheCompression::Zstd => "application/zstd",
        }
    }
}

impl fmt::Display for CacheCompression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Versioned FastCDC chunking parameters (`fastcdc-v1:<min>/<avg>/<max>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChunkingSpec {
    /// Minimum chunk size in bytes.
    pub min: u32,
    /// Average (target) chunk size in bytes; must be a power of two.
    pub avg: u32,
    /// Maximum chunk size in bytes.
    pub max: u32,
}

impl Default for ChunkingSpec {
    fn default() -> Self {
        Self {
            min: 64 * 1024,
            avg: 256 * 1024,
            max: 1024 * 1024,
        }
    }
}

impl ChunkingSpec {
    /// Validates the FastCDC parameter relationships.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.min < 64 {
            return Err(ArtifactError::InvalidInput(
                "chunking min must be at least 64 bytes".into(),
            ));
        }
        if self.max > 8 * 1024 * 1024 {
            return Err(ArtifactError::InvalidInput(
                "chunking max must not exceed 8 MiB".into(),
            ));
        }
        if self.min > self.avg || self.avg > self.max {
            return Err(ArtifactError::InvalidInput(
                "chunking requires min <= avg <= max".into(),
            ));
        }
        if !self.avg.is_power_of_two() {
            return Err(ArtifactError::InvalidInput(
                "chunking avg must be a power of two".into(),
            ));
        }
        Ok(())
    }

    /// Canonical versioned identifier.
    pub fn id(&self) -> String {
        format!("fastcdc-v1:{}/{}/{}", self.min, self.avg, self.max)
    }

    /// Parses the canonical identifier; rejects unknown algorithms or shapes.
    pub fn parse(value: &str) -> Result<Self, ArtifactError> {
        let rest = value.strip_prefix("fastcdc-v1:").ok_or_else(|| {
            ArtifactError::InvalidInput(format!(
                "unsupported chunking algorithm in `{value}` (expected fastcdc-v1)"
            ))
        })?;
        let mut parts = rest.split('/');
        let min = parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or_else(|| ArtifactError::InvalidInput("invalid chunking min".into()))?;
        let avg = parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or_else(|| ArtifactError::InvalidInput("invalid chunking avg".into()))?;
        let max = parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or_else(|| ArtifactError::InvalidInput("invalid chunking max".into()))?;
        if parts.next().is_some() {
            return Err(ArtifactError::InvalidInput(
                "chunking identifier has trailing components".into(),
            ));
        }
        let spec = Self { min, avg, max };
        spec.validate()?;
        Ok(spec)
    }
}

impl fmt::Display for ChunkingSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.id())
    }
}

/// One NAR chunk in a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NarChunk {
    /// BLAKE3-256 raw chunk content hash.
    pub content_hash: ArtifactHash,
    /// Byte offset in the uncompressed NAR.
    pub offset: u64,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
}

impl NarChunk {
    /// Validates one chunk against a chunking spec and limits.
    pub fn validate(&self, spec: &ChunkingSpec, limits: &CacheLimits) -> Result<(), ArtifactError> {
        if self.raw_len == 0 {
            return Err(ArtifactError::InvalidInput(
                "NAR chunk length must be greater than zero".into(),
            ));
        }
        if self.raw_len > u64::from(spec.max) {
            return Err(ArtifactError::LimitExceeded(format!(
                "NAR chunk length {} exceeds chunking max {}",
                self.raw_len, spec.max
            )));
        }
        if self.raw_len > limits.max_chunk_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "NAR chunk length {} exceeds limit {}",
                self.raw_len, limits.max_chunk_bytes
            )));
        }
        Ok(())
    }
}

/// One stored encoding of a raw chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChunkEncoding {
    /// Stored compression codec.
    pub codec: CacheCompression,
    /// Compression level for zstd, or `None` for uncompressed.
    #[serde(default)]
    pub level: Option<i32>,
    /// BLAKE3-256 of the encoded bytes.
    pub encoded_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
    /// Encoded chunk length in bytes.
    pub encoded_len: u64,
}

impl ChunkEncoding {
    /// Validates encoding metadata.
    pub fn validate(&self, raw_len: u64) -> Result<(), ArtifactError> {
        if self.raw_len != raw_len {
            return Err(ArtifactError::InvalidInput(
                "chunk encoding raw_len does not match chunk record".into(),
            ));
        }
        if self.raw_len == 0 || self.encoded_len == 0 {
            return Err(ArtifactError::InvalidInput(
                "chunk encoding lengths must be greater than zero".into(),
            ));
        }
        match (self.codec, self.level) {
            (CacheCompression::None, Some(_)) => Err(ArtifactError::InvalidInput(
                "uncompressed chunk encoding must not declare a level".into(),
            )),
            (CacheCompression::Zstd, Some(level)) if !(1..=22).contains(&level) => Err(
                ArtifactError::InvalidInput("zstd chunk encoding level must be 1..=22".into()),
            ),
            _ => Ok(()),
        }
    }

    /// Text codec tag used in storage paths.
    pub fn codec_tag(&self) -> String {
        match (self.codec, self.level) {
            (CacheCompression::None, _) => "none".to_string(),
            (CacheCompression::Zstd, Some(level)) => format!("zstd-{level}"),
            (CacheCompression::Zstd, None) => "zstd".to_string(),
        }
    }
}

/// Chunk metadata record stored in the index (never raw chunk bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChunkRecord {
    /// Raw content hash (BLAKE3).
    pub content_hash: ArtifactHash,
    /// Raw length in bytes.
    pub raw_len: u64,
    /// One or more stored encodings.
    pub encodings: Vec<ChunkEncoding>,
}

impl ChunkRecord {
    /// Validates the record and returns an error on duplicate encodings.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.raw_len == 0 {
            return Err(ArtifactError::InvalidInput(
                "chunk record raw_len must be greater than zero".into(),
            ));
        }
        if self.encodings.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "chunk record must have at least one encoding".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for encoding in &self.encodings {
            encoding.validate(self.raw_len)?;
            if !seen.insert((encoding.codec, encoding.level, encoding.encoded_hash)) {
                return Err(ArtifactError::InvalidInput(
                    "chunk record contains a duplicate encoding".into(),
                ));
            }
        }
        Ok(())
    }

    /// Total stored bytes for all encodings.
    pub fn stored_bytes(&self) -> u64 {
        self.encodings
            .iter()
            .map(|encoding| encoding.encoded_len)
            .fold(0u64, u64::saturating_add)
    }
}

/// One segment of a seekable compressed NAR variant mapping raw chunks to
/// stored bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NarVariantChunk {
    /// Raw offset in the uncompressed NAR.
    pub raw_offset: u64,
    /// Raw length in bytes.
    pub raw_len: u64,
    /// Offset in the stored variant file.
    pub encoded_offset: u64,
    /// Encoded length in bytes.
    pub encoded_len: u64,
}

/// HTTP-serving encoding variant keyed by `(nar_hash, compression, level)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NarVariant {
    /// SHA-256 of the uncompressed NAR.
    pub nar_hash: NixSha256,
    /// Compression codec.
    pub compression: CacheCompression,
    /// Compression level, when zstd.
    #[serde(default)]
    pub level: Option<i32>,
    /// SHA-256 of the stored (compressed) NAR.
    pub file_hash: NixSha256,
    /// Size of the stored file in bytes.
    pub file_size: u64,
    /// Seekable raw-to-stored segment map.
    pub chunks: Vec<NarVariantChunk>,
    /// Relative URL under `nar/` where the file is served.
    pub url: String,
    /// Creation time.
    pub created_at: Timestamp,
}

impl NarVariant {
    /// Validates structural offsets and segment map bounds.
    pub fn validate(&self, manifest: &CacheManifest) -> Result<(), ArtifactError> {
        if self.nar_hash != manifest.nar_hash {
            return Err(ArtifactError::InvalidInput(
                "variant nar_hash does not match manifest".into(),
            ));
        }
        if self.file_size == 0 {
            return Err(ArtifactError::InvalidInput(
                "variant file_size must be greater than zero".into(),
            ));
        }
        if self.compression == CacheCompression::None && self.level.is_some() {
            return Err(ArtifactError::InvalidInput(
                "uncompressed variant must not set a level".into(),
            ));
        }
        if self.compression == CacheCompression::None
            && (self.file_hash != self.nar_hash || self.file_size != manifest.nar_size)
        {
            return Err(ArtifactError::InvalidInput(
                "uncompressed variant must match manifest nar_hash/nar_size".into(),
            ));
        }
        if self.chunks.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "variant chunk map must not be empty".into(),
            ));
        }
        let mut raw_offset = 0u64;
        let mut encoded_offset = 0u64;
        for chunk in &self.chunks {
            if chunk.raw_len == 0 || chunk.encoded_len == 0 {
                return Err(ArtifactError::InvalidInput(
                    "variant chunk segment lengths must be greater than zero".into(),
                ));
            }
            if chunk.raw_offset != raw_offset || chunk.encoded_offset != encoded_offset {
                return Err(ArtifactError::InvalidInput(
                    "variant chunk map must be contiguous".into(),
                ));
            }
            raw_offset = raw_offset
                .checked_add(chunk.raw_len)
                .ok_or_else(|| ArtifactError::InvalidInput("variant raw offset overflow".into()))?;
            encoded_offset = encoded_offset
                .checked_add(chunk.encoded_len)
                .ok_or_else(|| {
                    ArtifactError::InvalidInput("variant encoded offset overflow".into())
                })?;
        }
        if raw_offset != manifest.nar_size || encoded_offset != self.file_size {
            return Err(ArtifactError::InvalidInput(
                "variant chunk map does not cover nar_size/file_size".into(),
            ));
        }
        crate::cache::nix::validate_relative_nar_url(&self.url)?;
        Ok(())
    }

    /// Variant key text.
    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.nar_hash,
            self.compression.as_str(),
            self.level
                .map(|l| l.to_string())
                .unwrap_or_else(|| "-".into())
        )
    }
}

/// Provenance attached to a cache manifest. All fields are optional and
/// bounded; secret-looking metadata is rejected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheProvenance {
    /// Building node identity, when known.
    #[serde(default)]
    pub builder_node_id: Option<NodeId>,
    /// Builder label or agent name, when known.
    #[serde(default)]
    pub builder: Option<String>,
    /// Derivation store path, when known.
    #[serde(default)]
    pub derivation: Option<String>,
    /// Hash of build inputs, when known.
    #[serde(default)]
    pub inputs_hash: Option<ArtifactHash>,
    /// Build/upload timestamp, when known.
    #[serde(default)]
    pub built_at: Option<Timestamp>,
    /// Source label (`local`, `http`, `cli`, ...).
    #[serde(default)]
    pub source: Option<String>,
    /// Additional small, non-secret metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl CacheProvenance {
    /// Validates provenance fields and metadata.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if let Some(builder) = &self.builder {
            validate_label("provenance.builder", builder)?;
        }
        if let Some(derivation) = &self.derivation {
            validate_nix_store_path(derivation)?;
        }
        if let Some(source) = &self.source {
            validate_label("provenance.source", source)?;
        }
        if self.metadata.len() > 16 {
            return Err(ArtifactError::LimitExceeded(
                "provenance metadata exceeds 16 entries".into(),
            ));
        }
        for (key, value) in &self.metadata {
            validate_label("provenance.metadata key", key)?;
            if value.len() > 512 || value.chars().any(char::is_control) {
                return Err(ArtifactError::InvalidInput(
                    "provenance metadata value must be <=512 control-free characters".into(),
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
                    "provenance metadata key `{key}` may carry secret material"
                )));
            }
        }
        Ok(())
    }
}

fn validate_label(field: &str, value: &str) -> Result<(), ArtifactError> {
    if value.is_empty()
        || value.len() > 128
        || value.trim() != value
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ArtifactError::InvalidInput(format!(
            "{field} must be a bounded token without whitespace"
        )));
    }
    Ok(())
}

/// Canonical, optionally node-signed NAR manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheManifest {
    /// Manifest format version (must be [`CACHE_MANIFEST_VERSION`]).
    pub version: u32,
    /// Namespace this manifest belongs to.
    pub namespace: CacheNamespace,
    /// Full store path this NAR belongs to.
    pub store_path: String,
    /// SHA-256 of the uncompressed NAR.
    pub nar_hash: NixSha256,
    /// Size of the uncompressed NAR.
    pub nar_size: u64,
    /// Versioned FastCDC identifier (`fastcdc-v1:<min>/<avg>/<max>`).
    pub chunking: String,
    /// Ordered NAR chunks.
    pub chunks: Vec<NarChunk>,
    /// Full referenced store paths, sorted and unique.
    #[serde(default)]
    pub references: Vec<String>,
    /// Deriver store path, when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// Optional content-addressed field.
    #[serde(default)]
    pub ca: Option<String>,
    /// Nix signatures preserved from uploaders/upstream.
    #[serde(default)]
    pub sigs: Vec<String>,
    /// Provenance metadata.
    #[serde(default)]
    pub provenance: CacheProvenance,
    /// Node id that signed this manifest, when signed.
    #[serde(default)]
    pub manifest_signer: Option<NodeId>,
    /// Ed25519 signature over canonical manifest bytes without this field.
    #[serde(default)]
    pub manifest_sig: Option<Signature>,
    /// Creation time.
    pub created_at: Timestamp,
}

impl CacheManifest {
    /// Builds a manifest skeleton without signature and with default
    /// provenance; callers fill chunks/sigs and sign as needed.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        namespace: CacheNamespace,
        store_path: String,
        nar_hash: NixSha256,
        nar_size: u64,
        chunking: ChunkingSpec,
        chunks: Vec<NarChunk>,
        references: Vec<String>,
        deriver: Option<String>,
        ca: Option<String>,
        sigs: Vec<String>,
        provenance: CacheProvenance,
        created_at: Timestamp,
    ) -> Self {
        Self {
            version: CACHE_MANIFEST_VERSION,
            namespace,
            store_path,
            nar_hash,
            nar_size,
            chunking: chunking.id(),
            chunks,
            references,
            deriver,
            ca,
            sigs,
            provenance,
            manifest_signer: None,
            manifest_sig: None,
            created_at,
        }
    }

    /// Validates structure, hashes, chunk layout, closure fields and signature.
    pub fn validate(&self, limits: &CacheLimits) -> Result<(), ArtifactError> {
        limits.validate()?;
        if self.version != CACHE_MANIFEST_VERSION {
            return Err(ArtifactError::InvalidInput(format!(
                "unsupported cache manifest version {}",
                self.version
            )));
        }
        self.namespace.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if self.nar_size == 0 || self.nar_size > limits.max_nar_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "manifest nar_size {} is outside 1..={}",
                self.nar_size, limits.max_nar_bytes
            )));
        }
        let spec = ChunkingSpec::parse(&self.chunking)?;
        if self.chunks.len() > limits.max_chunks {
            return Err(ArtifactError::LimitExceeded(format!(
                "manifest has {} chunks, maximum is {}",
                self.chunks.len(),
                limits.max_chunks
            )));
        }
        if self.chunks.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "manifest must contain at least one chunk".into(),
            ));
        }
        let mut offset = 0u64;
        let mut chunks_set = BTreeSet::new();
        for chunk in &self.chunks {
            if chunk.offset != offset {
                return Err(ArtifactError::InvalidInput(
                    "manifest chunks must be contiguous and ordered".into(),
                ));
            }
            chunk.validate(&spec, limits)?;
            offset = offset
                .checked_add(chunk.raw_len)
                .ok_or_else(|| ArtifactError::LimitExceeded("chunk size overflow".into()))?;
            chunks_set.insert(chunk.content_hash);
        }
        if offset != self.nar_size {
            return Err(ArtifactError::InvalidInput(
                "manifest chunk lengths must sum to nar_size".into(),
            ));
        }
        if self.references.len() > limits.max_closure_paths {
            return Err(ArtifactError::LimitExceeded(format!(
                "manifest references exceed {} paths",
                limits.max_closure_paths
            )));
        }
        let mut previous: Option<&str> = None;
        for reference in &self.references {
            validate_nix_store_path(reference)?;
            if let Some(previous) = previous {
                if reference.as_str() <= previous {
                    return Err(ArtifactError::InvalidInput(
                        "manifest references must be sorted and unique".into(),
                    ));
                }
            }
            previous = Some(reference.as_str());
        }
        if let Some(deriver) = &self.deriver {
            validate_nix_store_path(deriver)?;
        }
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
        }
        let mut sig_names = BTreeSet::new();
        for signature in &self.sigs {
            let (name, _) = parse_nix_signature(signature)?;
            if !sig_names.insert(name) {
                return Err(ArtifactError::InvalidInput(
                    "manifest sigs contain duplicate key names".into(),
                ));
            }
        }
        self.provenance.validate()?;
        match (&self.manifest_signer, &self.manifest_sig) {
            (Some(_), Some(_)) => self.verify_signature()?,
            (None, None) => {}
            (Some(_), None) => {
                return Err(ArtifactError::InvalidInput(
                    "manifest_signer set without manifest_sig".into(),
                ))
            }
            (None, Some(_)) => {
                return Err(ArtifactError::InvalidInput(
                    "manifest_sig set without manifest_signer".into(),
                ))
            }
        }
        let encoded_len = self.canonical_bytes()?.len();
        if encoded_len > limits.max_manifest_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "manifest size {encoded_len} exceeds {} bytes",
                limits.max_manifest_bytes
            )));
        }
        let _ = chunks_set;
        Ok(())
    }

    /// Canonical signing bytes: the manifest without `manifest_signature`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, ArtifactError> {
        canonical_json_without_fields(self, &["manifest_sig"])
            .map_err(|error| ArtifactError::InvalidInput(error.to_string()))
    }

    /// Canonical complete manifest bytes.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, ArtifactError> {
        canonical_json(self).map_err(|error| ArtifactError::InvalidInput(error.to_string()))
    }

    /// Parses strict canonical manifest bytes.
    pub fn parse_canonical(bytes: &[u8], max_bytes: usize) -> Result<Self, ArtifactError> {
        decode_canonical(
            bytes,
            &JsonLimits {
                max_bytes,
                ..JsonLimits::default()
            },
        )
        .map_err(|error| ArtifactError::InvalidInput(error.to_string()))
    }

    /// Content hash of the canonical manifest bytes (BLAKE3-256).
    pub fn manifest_hash(&self) -> Result<ArtifactHash, ArtifactError> {
        Ok(ArtifactHash::of_bytes(&self.canonical_bytes()?))
    }

    /// Signs the manifest with a node keypair.
    pub fn sign(&mut self, key: &NodeKeypair) -> Result<(), ArtifactError> {
        self.manifest_signer = Some(key.node_id());
        let bytes = self.signing_bytes()?;
        self.manifest_sig = Some(key.sign(&bytes));
        Ok(())
    }

    /// Verifies the manifest node signature against `manifest_signer`.
    pub fn verify_signature(&self) -> Result<(), ArtifactError> {
        let Some(signer) = &self.manifest_signer else {
            return Err(ArtifactError::SignatureInvalid(
                "manifest signer is missing".into(),
            ));
        };
        let Some(signature) = &self.manifest_sig else {
            return Err(ArtifactError::SignatureInvalid(
                "manifest signature is missing".into(),
            ));
        };
        let bytes = self.signing_bytes()?;
        if !signer.verify(&bytes, signature) {
            return Err(ArtifactError::SignatureInvalid(
                "manifest signature does not verify".into(),
            ));
        }
        Ok(())
    }

    /// Nix fingerprint signed by cache keys.
    pub fn fingerprint(&self) -> Result<String, ArtifactError> {
        store_path_fingerprint(
            &self.store_path,
            self.nar_hash,
            self.nar_size,
            &self.references,
        )
    }

    /// Deriver base name for `NarInfo.Deriver`.
    pub fn deriver_basename(&self) -> Result<Option<String>, ArtifactError> {
        match &self.deriver {
            Some(deriver) => {
                validate_nix_store_path(deriver)?;
                let base = deriver
                    .strip_prefix("/nix/store/")
                    .ok_or_else(|| ArtifactError::InvalidStorePath(deriver.clone()))?;
                validate_reference_basename(base)?;
                Ok(Some(base.to_string()))
            }
            None => Ok(None),
        }
    }

    /// Reference base names for `NarInfo.References`.
    pub fn reference_basenames(&self) -> Result<Vec<String>, ArtifactError> {
        let mut names = Vec::with_capacity(self.references.len());
        for reference in &self.references {
            let base = reference
                .strip_prefix("/nix/store/")
                .ok_or_else(|| ArtifactError::InvalidStorePath(reference.clone()))?;
            validate_reference_basename(base)?;
            names.push(base.to_string());
        }
        Ok(names)
    }

    /// Builds the protocol narinfo for a concrete variant and signature list.
    pub fn narinfo(
        &self,
        variant: &NarVariant,
        sigs: Vec<String>,
        limits: &CacheLimits,
    ) -> Result<NarInfo, ArtifactError> {
        self.validate(limits)?;
        variant.validate(self)?;
        let info = NarInfo {
            store_path: self.store_path.clone(),
            url: variant.url.clone(),
            compression: variant.compression,
            file_hash: variant.file_hash,
            file_size: variant.file_size,
            nar_hash: self.nar_hash,
            nar_size: self.nar_size,
            references: self.reference_basenames()?,
            deriver: self.deriver_basename()?,
            sigs,
            ca: self.ca.clone(),
        };
        info.validate(limits)?;
        Ok(info)
    }
}

/// Whether chunks are physically shared across namespaces or isolated per
/// namespace. Metadata is always namespace-isolated; shared pools are opt-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChunkPoolMode {
    /// Each namespace has its own chunk object namespace.
    #[default]
    Isolated,
    /// Physical chunk objects are deduplicated across namespaces; access
    /// remains authorized through manifests/grants.
    Shared,
}

impl ChunkPoolMode {
    /// Storage scope segment.
    pub fn scope_key(self, namespace: &CacheNamespace) -> String {
        match self {
            ChunkPoolMode::Isolated => format!("ns-{}", namespace.as_str()),
            ChunkPoolMode::Shared => "shared".to_string(),
        }
    }
}

/// Conflict handling policy for same store path with different NAR hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Reject the conflicting upload and record it.
    #[default]
    Reject,
    /// Store the incoming manifest as quarantined (not active) and record it.
    Quarantine,
    /// Allow replacement only for content-addressed paths (`ca` present);
    /// non-CA paths are still rejected.
    AllowContentAddressed,
}

/// Proof-of-possession policy for deduplicated pushes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProofOfPossessionPolicy {
    /// No proof required.
    Disabled,
    /// If referenced NAR/chunks already exist, the pusher must prove it has
    /// the content (streamed NAR verification or chunk proofs).
    #[default]
    RequireOnDuplicate,
}

/// Per-namespace trust, conflict and proof-of-possession policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheTrustPolicy {
    /// Trusted Nix public keys (`<name>:<base64>`) for incoming signatures.
    #[serde(default)]
    pub trusted_nix_keys: Vec<String>,
    /// Trusted builder node ids.
    #[serde(default)]
    pub trusted_builders: Vec<NodeId>,
    /// Require a valid node signature on incoming manifests.
    #[serde(default = "default_true")]
    pub require_manifest_signature: bool,
    /// Require a trusted Nix signature on non-CA paths.
    #[serde(default = "default_true")]
    pub require_nix_signatures: bool,
    /// Explicit development-mode bypass: accept unsigned content.
    #[serde(default)]
    pub allow_unsigned: bool,
    /// Conflict handling policy.
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
    /// Proof-of-possession policy.
    #[serde(default)]
    pub proof_of_possession: ProofOfPossessionPolicy,
    /// Require references to already be present in the namespace.
    #[serde(default = "default_true")]
    pub require_closure_complete: bool,
}

fn default_true() -> bool {
    true
}

impl Default for CacheTrustPolicy {
    fn default() -> Self {
        Self {
            trusted_nix_keys: Vec::new(),
            trusted_builders: Vec::new(),
            require_manifest_signature: true,
            require_nix_signatures: true,
            allow_unsigned: false,
            conflict_policy: ConflictPolicy::Reject,
            proof_of_possession: ProofOfPossessionPolicy::RequireOnDuplicate,
            require_closure_complete: true,
        }
    }
}

impl CacheTrustPolicy {
    /// Validates trust material and unique key names.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        let mut key_names = BTreeSet::new();
        for key in &self.trusted_nix_keys {
            let (name, _) = parse_nix_public_key(key)?;
            if !key_names.insert(name.clone()) {
                return Err(ArtifactError::InvalidInput(format!(
                    "trusted_nix_keys contains duplicate key `{name}`"
                )));
            }
        }
        let mut builders = BTreeSet::new();
        for builder in &self.trusted_builders {
            if !builders.insert(*builder) {
                return Err(ArtifactError::InvalidInput(
                    "trusted_builders contains duplicates".into(),
                ));
            }
        }
        Ok(())
    }

    /// Verifies manifest signature and builder provenance.
    pub fn verify_manifest(&self, manifest: &CacheManifest) -> Result<(), ArtifactError> {
        self.validate()?;
        manifest.validate(&CacheLimits::default())?;
        if !self.allow_unsigned && self.require_manifest_signature {
            if manifest.manifest_sig.is_none() {
                return Err(ArtifactError::SignatureInvalid(
                    "manifest signature is required".into(),
                ));
            }
            manifest.verify_signature()?;
            if !self.trusted_builders.is_empty() {
                let signer = manifest
                    .manifest_signer
                    .as_ref()
                    .ok_or_else(|| ArtifactError::SignatureInvalid("missing signer".into()))?;
                if !self.trusted_builders.contains(signer) {
                    return Err(ArtifactError::SignatureInvalid(format!(
                        "manifest signer {signer} is not a trusted builder"
                    )));
                }
            }
        } else if manifest.manifest_sig.is_some() {
            manifest.verify_signature()?;
        }
        if let Some(builder) = &manifest.provenance.builder_node_id {
            if !self.trusted_builders.is_empty() && !self.trusted_builders.contains(builder) {
                return Err(ArtifactError::SignatureInvalid(format!(
                    "builder node {builder} is not a trusted builder"
                )));
            }
        }
        Ok(())
    }

    /// Verifies Nix signatures for a manifest, preserving CA exemptions.
    pub fn verify_nix_signatures(&self, manifest: &CacheManifest) -> Result<(), ArtifactError> {
        self.verify_nix_signatures_with_revoked(manifest, &BTreeSet::new())
    }

    /// Verifies Nix signatures while excluding revoked key ids (fail-closed).
    pub fn verify_nix_signatures_with_revoked(
        &self,
        manifest: &CacheManifest,
        revoked_key_names: &BTreeSet<String>,
    ) -> Result<(), ArtifactError> {
        self.validate()?;
        if self.allow_unsigned || !self.require_nix_signatures || manifest.ca.is_some() {
            return Ok(());
        }
        let fingerprint = manifest.fingerprint()?;
        let trusted: Vec<String> = self
            .trusted_nix_keys
            .iter()
            .filter(|key| {
                parse_nix_public_key(key)
                    .map(|(name, _)| !revoked_key_names.contains(&name))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if verify_nix_fingerprint(&fingerprint, &manifest.sigs, &trusted)? {
            Ok(())
        } else if manifest.sigs.iter().any(|sig| {
            crate::artifact::parse_nix_signature(sig)
                .map(|(name, _)| revoked_key_names.contains(&name))
                .unwrap_or(false)
        }) {
            Err(ArtifactError::UntrustedNixSignature(format!(
                "signature for {} is revoked",
                manifest.store_path
            )))
        } else {
            Err(ArtifactError::UntrustedNixSignature(format!(
                "no trusted Nix signature for {}",
                manifest.store_path
            )))
        }
    }
}

/// Namespace quota (hard, fail-closed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheQuota {
    /// Maximum stored bytes (chunks + variants + manifests).
    pub max_bytes: u64,
    /// Maximum active manifests.
    pub max_manifests: u64,
    /// Maximum distinct chunks.
    pub max_chunks: u64,
    /// Maximum pins.
    pub max_pins: u64,
}

impl Default for CacheQuota {
    fn default() -> Self {
        Self {
            max_bytes: 10 * 1024 * 1024 * 1024,
            max_manifests: 100_000,
            max_chunks: 1_000_000,
            max_pins: 10_000,
        }
    }
}

impl CacheQuota {
    /// Validates non-zero bounds.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.max_bytes == 0
            || self.max_manifests == 0
            || self.max_chunks == 0
            || self.max_pins == 0
        {
            return Err(ArtifactError::InvalidInput(
                "cache quota bounds must be greater than zero".into(),
            ));
        }
        Ok(())
    }

    /// Checks whether `additional` bytes fit within the quota.
    pub fn check_bytes(&self, used: u64, additional: u64) -> Result<(), ArtifactError> {
        if used.saturating_add(additional) > self.max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "cache quota exceeded: used {used} + {additional} > {} bytes",
                self.max_bytes
            )));
        }
        Ok(())
    }
}

/// Namespace record: policy, quota, chunk pool mode and defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheNamespaceRecord {
    /// Namespace identifier.
    pub namespace: CacheNamespace,
    /// Chunk pool isolation mode.
    #[serde(default)]
    pub chunk_pool: ChunkPoolMode,
    /// Hard quota.
    #[serde(default)]
    pub quota: CacheQuota,
    /// Trust and conflict policy.
    #[serde(default)]
    pub trust: CacheTrustPolicy,
    /// Default encoding served over HTTP.
    #[serde(default)]
    pub default_compression: CacheCompression,
    /// Zstd compression level for chunks/variants.
    #[serde(default)]
    pub compression_level: Option<i32>,
    /// Creation time.
    pub created_at: Timestamp,
}

impl CacheNamespaceRecord {
    /// Validates the namespace record.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        self.quota.validate()?;
        self.trust.validate()?;
        if let Some(level) = self.compression_level {
            if !(1..=22).contains(&level) {
                return Err(ArtifactError::InvalidInput(
                    "compression_level must be 1..=22".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Pin/lease kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CachePinKind {
    /// Operator-created manual pin.
    #[default]
    Manual,
    /// Generation retention pin.
    Generation,
    /// Rollout retention pin.
    Rollout,
    /// Desired-state pin.
    DesiredState,
    /// Pending upload reservation lease.
    PendingUpload,
}

impl CachePinKind {
    /// Parses pin kind text.
    pub fn parse(value: &str) -> Result<Self, ArtifactError> {
        match value {
            "manual" => Ok(Self::Manual),
            "generation" => Ok(Self::Generation),
            "rollout" => Ok(Self::Rollout),
            "desired_state" => Ok(Self::DesiredState),
            "pending_upload" => Ok(Self::PendingUpload),
            other => Err(ArtifactError::InvalidInput(format!(
                "unknown pin kind `{other}`"
            ))),
        }
    }
}

/// Pin/lease record. Expiry is fail-closed: expired pins do not protect GC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePin {
    /// Pin identifier.
    pub id: Uuid,
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Store path pinned.
    pub store_path: String,
    /// Whether the reference closure is pinned too.
    #[serde(default = "default_true")]
    pub closure: bool,
    /// Owner label (actor/agent/coordinator).
    pub owner: String,
    /// Pin kind.
    #[serde(default)]
    pub kind: CachePinKind,
    /// Creation time.
    pub created_at: Timestamp,
    /// Expiry time; `None` means no expiry.
    #[serde(default)]
    pub expires_at: Option<Timestamp>,
    /// Correlation id for audit.
    #[serde(default)]
    pub correlation_id: Option<String>,
}

impl CachePin {
    /// Validates the pin record.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        validate_nix_store_path(&self.store_path)?;
        validate_label("pin.owner", &self.owner)?;
        if let Some(expires_at) = self.expires_at {
            if expires_at <= self.created_at {
                return Err(ArtifactError::InvalidInput(
                    "pin expires_at must be after created_at".into(),
                ));
            }
        }
        Ok(())
    }

    /// Whether the pin is expired at `now` (fail-closed at exact expiry).
    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at.is_some_and(|expires_at| now >= expires_at)
    }
}

/// Conflict record for a store path with differing NAR hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheConflictRecord {
    /// Conflict record id.
    pub id: Uuid,
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Store path.
    pub store_path: String,
    /// Existing active NAR hash.
    pub existing_nar_hash: NixSha256,
    /// Incoming NAR hash.
    pub incoming_nar_hash: NixSha256,
    /// Existing manifest hash.
    pub existing_manifest_hash: ArtifactHash,
    /// Incoming manifest hash, when built.
    #[serde(default)]
    pub incoming_manifest_hash: Option<ArtifactHash>,
    /// Whether the incoming manifest was quarantined.
    pub quarantined: bool,
    /// Actor/correlation details (safe identifiers only).
    #[serde(default)]
    pub actor: Option<String>,
    /// Correlation id.
    #[serde(default)]
    pub correlation_id: Option<String>,
    /// Recording time.
    pub recorded_at: Timestamp,
}

impl CacheConflictRecord {
    /// Validates the record.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if let Some(actor) = &self.actor {
            validate_label("conflict.actor", actor)?;
        }
        Ok(())
    }
}

/// Upload transaction state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UploadState {
    /// Reservation created; content not yet staged.
    Pending,
    /// Chunks staged and verified; manifest not yet committed.
    Staged,
    /// Committed (terminal; transactions are normally removed after commit).
    Committed,
    /// Failed/cancelled (terminal; normally removed).
    Failed,
}

/// Pending upload transaction persisted in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadTransaction {
    /// Transaction id.
    pub id: Uuid,
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Store path being uploaded.
    pub store_path: String,
    /// Expected NAR hash, when known before staging.
    #[serde(default)]
    pub nar_hash: Option<NixSha256>,
    /// Expected NAR size in bytes.
    pub nar_size: u64,
    /// Reserved bytes (quota hold).
    pub reserved_bytes: u64,
    /// Current state.
    pub state: UploadState,
    /// Content hashes staged by this transaction.
    #[serde(default)]
    pub staged_chunks: Vec<ArtifactHash>,
    /// Newly written encoded hashes (for failed-upload cleanup).
    #[serde(default)]
    pub staged_encodings: Vec<ArtifactHash>,
    /// Actor label.
    #[serde(default)]
    pub actor: Option<String>,
    /// Correlation id.
    #[serde(default)]
    pub correlation_id: Option<String>,
    /// Creation time.
    pub created_at: Timestamp,
    /// Expiry time (pending leases fail-closed).
    pub expires_at: Timestamp,
}

impl UploadTransaction {
    /// Whether the transaction expired at `now`.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        now >= self.expires_at
    }

    /// Validates the transaction record.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if self.nar_size == 0 {
            return Err(ArtifactError::InvalidInput(
                "upload transaction nar_size must be greater than zero".into(),
            ));
        }
        if self.expires_at <= self.created_at {
            return Err(ArtifactError::InvalidInput(
                "upload transaction expires_at must be after created_at".into(),
            ));
        }
        Ok(())
    }
}

/// Proof-of-possession evidence supplied with a duplicate/dedup upload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PossessionProof {
    /// Whether the complete NAR was streamed and verified by the server.
    #[serde(default)]
    pub full_nar_verified: bool,
    /// Raw chunk content hashes the pusher proved by streaming hashes.
    #[serde(default)]
    pub chunk_hashes: Vec<ArtifactHash>,
}

impl PossessionProof {
    /// Whether this proof satisfies a policy for deduplicated content.
    pub fn satisfies(&self, policy: ProofOfPossessionPolicy) -> bool {
        match policy {
            ProofOfPossessionPolicy::Disabled => true,
            ProofOfPossessionPolicy::RequireOnDuplicate => {
                self.full_nar_verified || !self.chunk_hashes.is_empty()
            }
        }
    }
}

/// Tombstone recorded for verifiable deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheTombstone {
    /// Tombstone id.
    pub id: Uuid,
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Deleted store path, when path-scoped.
    #[serde(default)]
    pub store_path: Option<String>,
    /// Deleted manifest hash, when available.
    #[serde(default)]
    pub manifest_hash: Option<ArtifactHash>,
    /// Deletion reason.
    pub reason: String,
    /// Deletion time.
    pub deleted_at: Timestamp,
    /// Correlation id.
    #[serde(default)]
    pub correlation_id: Option<String>,
}

impl CacheTombstone {
    /// Validates the tombstone.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        if let Some(path) = &self.store_path {
            validate_nix_store_path(path)?;
        }
        validate_label("tombstone.reason", &self.reason)?;
        Ok(())
    }
}

/// Aggregate usage counters per namespace for status/metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheMetrics {
    /// Total handled requests (HTTP and internal operations).
    #[serde(default)]
    pub requests: u64,
    /// Bytes uploaded/accepted.
    #[serde(default)]
    pub bytes_uploaded: u64,
    /// Bytes served/read.
    #[serde(default)]
    pub bytes_served: u64,
    /// Bytes saved by chunk dedup.
    #[serde(default)]
    pub bytes_deduplicated: u64,
    /// Chunks written.
    #[serde(default)]
    pub chunks_written: u64,
    /// Chunks deduplicated.
    #[serde(default)]
    pub chunks_deduplicated: u64,
    /// GC runs.
    #[serde(default)]
    pub gc_runs: u64,
    /// Bytes reclaimed by GC/deletion.
    #[serde(default)]
    pub bytes_reclaimed: u64,
    /// Conflict rejections/quarantines.
    #[serde(default)]
    pub conflicts: u64,
    /// Verification failures/corruption detections.
    #[serde(default)]
    pub verify_failures: u64,
    /// Scrub runs (periodic or on-demand).
    #[serde(default)]
    pub scrub_runs: u64,
    /// Issues detected by scrub.
    #[serde(default)]
    pub scrub_issues: u64,
    /// Repair actions executed.
    #[serde(default)]
    pub scrub_repairs: u64,
    /// Corrupt objects quarantined/deleted by repair.
    #[serde(default)]
    pub scrub_quarantined: u64,
    /// Manifests currently active.
    #[serde(default)]
    pub manifests: u64,
    /// Chunks currently stored.
    #[serde(default)]
    pub chunks: u64,
    /// Variants currently stored.
    #[serde(default)]
    pub variants: u64,
    /// Pins currently active (including unexpired future expiries).
    #[serde(default)]
    pub pins: u64,
    /// Used storage bytes.
    #[serde(default)]
    pub used_bytes: u64,
    /// Peer/Tier 0/Tier 1/source metrics (additive counters).
    #[serde(default)]
    pub peer: CachePeerMetrics,
    /// Policy-gated build-through counters.
    #[serde(default)]
    pub build_through: CacheBuildThroughMetrics,
}

/// Usage event emitted by cache operations (metering/audit correlation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheUsageEvent {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Operation class.
    pub operation: CacheUsageOperation,
    /// Input bytes (upload/read).
    #[serde(default)]
    pub bytes_in: u64,
    /// Output bytes (served).
    #[serde(default)]
    pub bytes_out: u64,
    /// Bytes deduplicated (not stored again).
    #[serde(default)]
    pub bytes_deduplicated: u64,
    /// Bytes reclaimed (GC/delete).
    #[serde(default)]
    pub bytes_reclaimed: u64,
    /// Number of requests represented.
    #[serde(default)]
    pub requests: u64,
    /// Manifests affected.
    #[serde(default)]
    pub manifests: u64,
    /// Chunks affected.
    #[serde(default)]
    pub chunks: u64,
    /// Number of chunks writing succeeded.
    #[serde(default)]
    pub chunks_written: u64,
    /// Number of chunks deduplicated.
    #[serde(default)]
    pub chunks_deduplicated: u64,
    /// Correlation id for platform metering/audit.
    #[serde(default)]
    pub correlation_id: Option<String>,
    /// Actor label (no secrets).
    #[serde(default)]
    pub actor: Option<String>,
    /// Event time.
    pub at: Timestamp,
}

impl CacheUsageEvent {
    /// Validates event identifiers.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        if let Some(actor) = &self.actor {
            validate_label("usage.actor", actor)?;
        }
        if let Some(correlation) = &self.correlation_id {
            validate_label("usage.correlation_id", correlation)?;
        }
        Ok(())
    }
}

/// Closed usage operation taxonomy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheUsageOperation {
    /// NAR upload/commit.
    Upload,
    /// HTTP read/serve.
    Serve,
    /// Integrity verification.
    Verify,
    /// Garbage collection.
    Gc,
    /// Pin creation.
    Pin,
    /// Pin removal.
    Unpin,
    /// Deletion/tombstone.
    Delete,
    /// Index rebuild.
    Rebuild,
    /// Namespace data export.
    Export,
    /// Trust/conflict event.
    Conflict,
    /// Tier 0 on-demand serving from the local Nix store.
    Tier0Serve,
    /// Client-side multi-source cache fetch/import.
    Fetch,
    /// Explicit policy-gated prefetch (store or Tier 1b).
    Prefetch,
    /// Policy-gated build-through via `exec.build`.
    BuildThrough,
    /// Non-destructive scrub/integrity scan.
    Scrub,
    /// Policy-gated repair/self-heal operation.
    Repair,
}

/// One marked/retained manifest in a GC plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcRetained {
    /// Store path kept.
    pub store_path: String,
    /// Manifest hash kept.
    pub manifest_hash: ArtifactHash,
    /// Reason (`pin`, `closure`, `grace`, `pending_upload`).
    pub reason: String,
    /// Pin ids protecting the path, when applicable.
    #[serde(default)]
    pub pin_ids: Vec<Uuid>,
}

/// One collectable manifest candidate in a GC plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcManifestCandidate {
    /// Store path removed.
    pub store_path: String,
    /// Manifest hash removed.
    pub manifest_hash: ArtifactHash,
    /// Raw NAR size in bytes.
    pub nar_size: u64,
    /// Stored manifest bytes.
    pub manifest_bytes: u64,
}

/// One collectable chunk candidate in a GC plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcChunkCandidate {
    /// Raw content hash.
    pub content_hash: ArtifactHash,
    /// Encodings that can be removed.
    pub encoded_hashes: Vec<ArtifactHash>,
    /// Bytes reclaimed.
    pub bytes_reclaimable: u64,
}

/// One collectable variant candidate in a GC plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcVariantCandidate {
    /// Variant key.
    pub key: String,
    /// Relative URL.
    pub url: String,
    /// File bytes reclaimed.
    pub bytes_reclaimable: u64,
}

/// Missing reference discovered while marking a pinned closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcMissingReference {
    /// Path whose closure referenced the missing path.
    pub from: String,
    /// Missing referenced path.
    pub missing: String,
}

/// Dry-run or executable GC plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcPlan {
    /// Namespace evaluated.
    pub namespace: CacheNamespace,
    /// Whether this plan was dry-run.
    pub dry_run: bool,
    /// Creation time.
    pub created_at: Timestamp,
    /// Grace cutoff; manifests newer than this are retained when unpinned.
    pub grace_until: Timestamp,
    /// Retained manifests with reasons.
    pub retained: Vec<CacheGcRetained>,
    /// Manifests selected for removal.
    pub manifests: Vec<CacheGcManifestCandidate>,
    /// Chunks selected for removal.
    pub chunks: Vec<CacheGcChunkCandidate>,
    /// Variants selected for removal.
    pub variants: Vec<CacheGcVariantCandidate>,
    /// Missing references discovered while traversing pinned closures.
    #[serde(default)]
    pub missing_references: Vec<CacheGcMissingReference>,
    /// Total bytes reclaimable.
    pub bytes_reclaimable: u64,
}

impl CacheGcPlan {
    /// Canonical hash for audit/plan binding.
    pub fn plan_hash(&self) -> Result<String, ArtifactError> {
        let bytes = canonical_json(self).map_err(|e| ArtifactError::InvalidInput(e.to_string()))?;
        let digest = Sha256::digest(&bytes);
        Ok(format!("sha256:{:x}", digest))
    }
}

/// Result of executing GC (metadata committed before deletes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcReport {
    /// The executed plan.
    pub plan: CacheGcPlan,
    /// Whether metadata/objects were actually removed.
    pub executed: bool,
    /// Manifests removed.
    pub manifests_removed: u64,
    /// Chunks removed from metadata.
    pub chunks_removed: u64,
    /// Physical chunk objects deleted.
    pub physical_objects_deleted: u64,
    /// Variants removed.
    pub variants_removed: u64,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
}

/// Integrity verification finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheVerifyIssue {
    /// Store path affected, when known.
    #[serde(default)]
    pub store_path: Option<String>,
    /// Chunk content hash affected, when chunk-scoped.
    #[serde(default)]
    pub chunk_hash: Option<ArtifactHash>,
    /// Issue kind (`missing_chunk`, `hash_mismatch`, `bad_manifest`, `bad_variant`, `corrupt_nar`).
    pub kind: String,
    /// Safe detail without secrets/paths beyond store path identifiers.
    pub detail: String,
}

/// Result of `cache verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheVerifyReport {
    /// Namespace verified.
    pub namespace: CacheNamespace,
    /// Whether everything verified.
    pub ok: bool,
    /// Manifests checked.
    pub manifests_checked: u64,
    /// Chunks checked.
    pub chunks_checked: u64,
    /// Variants checked.
    pub variants_checked: u64,
    /// Issues found.
    #[serde(default)]
    pub issues: Vec<CacheVerifyIssue>,
}

/// Result of namespace data export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheExportReport {
    /// Namespace exported.
    pub namespace: CacheNamespace,
    /// Destination directory.
    pub destination: String,
    /// Manifests exported.
    pub manifests: u64,
    /// Chunk objects exported.
    pub chunks: u64,
    /// Variants exported.
    pub variants: u64,
    /// Total bytes exported.
    pub bytes: u64,
}

/// Result of namespace deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheDeleteReport {
    /// Namespace affected.
    pub namespace: CacheNamespace,
    /// Whether the whole namespace was deleted.
    pub namespace_deleted: bool,
    /// Paths deleted.
    pub paths_deleted: Vec<String>,
    /// Manifests removed.
    pub manifests_removed: u64,
    /// Chunks whose metadata was removed.
    pub chunks_removed: u64,
    /// Physical objects deleted.
    pub physical_objects_deleted: u64,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
    /// Tombstone ids recorded.
    pub tombstones: Vec<Uuid>,
}

/// Result of index rebuild.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheRebuildReport {
    /// Namespace rebuilt.
    pub namespace: CacheNamespace,
    /// Manifests recovered.
    pub manifests_recovered: u64,
    /// Chunks recovered.
    pub chunks_recovered: u64,
    /// References or entries skipped as invalid.
    pub invalid_objects: u64,
    /// Whether the existing index was reset before rebuilding.
    pub reset: bool,
}

/// Complete operator-facing cache status for one namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStatus {
    /// Namespace status.
    pub namespace: CacheNamespace,
    /// Chunk pool mode.
    pub chunk_pool: ChunkPoolMode,
    /// Configured quota.
    pub quota: CacheQuota,
    /// Active manifests.
    pub manifests: u64,
    /// Distinct chunks.
    pub chunks: u64,
    /// Stored encodings.
    pub encoded_chunks: u64,
    /// Stored HTTP variants.
    pub variants: u64,
    /// Active pins.
    pub pins: u64,
    /// Active (unexpired) upload transactions.
    pub active_uploads: u64,
    /// Recorded conflicts.
    pub conflicts: u64,
    /// Used bytes.
    pub used_bytes: u64,
    /// Remaining quota bytes.
    pub available_bytes: u64,
    /// Usage counters.
    pub metrics: CacheMetrics,
    /// HTTP listener address when enabled/started.
    #[serde(default)]
    pub http_listen: Option<String>,
    /// Tier 0 local-store on-demand serving status.
    #[serde(default)]
    pub tier0: CacheTier0Status,
    /// Tier 1 bounded staging runtime status.
    #[serde(default)]
    pub staging: CacheStageStats,
    /// Optional Tier 1b bounded peer-cache status.
    #[serde(default)]
    pub tier1b: CachePeerCacheStats,
    /// Rollout-aware seeding state.
    #[serde(default)]
    pub seeding: CacheSeedingStatus,
    /// Policy-gated build-through status.
    #[serde(default)]
    pub build_through: CacheBuildThroughStatus,
}

/// Metadata for one local Nix store path exported as a raw NAR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathMetadata {
    /// Full store path.
    pub store_path: String,
    /// SHA-256 of the raw NAR.
    pub nar_hash: NixSha256,
    /// Raw NAR size in bytes.
    pub nar_size: u64,
    /// Full reference store paths, sorted and unique.
    #[serde(default)]
    pub references: Vec<String>,
    /// Deriver store path, when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// Content-addressed field, when Nix reports one.
    #[serde(default)]
    pub ca: Option<String>,
    /// Existing Nix signatures.
    #[serde(default)]
    pub signatures: Vec<String>,
}

impl StorePathMetadata {
    /// Validates the metadata.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        validate_nix_store_path(&self.store_path)?;
        if self.nar_size == 0 {
            return Err(ArtifactError::InvalidInput(
                "store path metadata nar_size must be greater than zero".into(),
            ));
        }
        let mut previous: Option<&str> = None;
        for reference in &self.references {
            validate_nix_store_path(reference)?;
            if let Some(previous) = previous {
                if reference.as_str() <= previous {
                    return Err(ArtifactError::InvalidInput(
                        "store path references must be sorted and unique".into(),
                    ));
                }
            }
            previous = Some(reference.as_str());
        }
        if let Some(deriver) = &self.deriver {
            validate_nix_store_path(deriver)?;
        }
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
        }
        for signature in &self.signatures {
            parse_nix_signature(signature)?;
        }
        Ok(())
    }
}

/// One manifest included in a namespace export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheExportManifest {
    /// Manifest content.
    pub manifest: CacheManifest,
    /// Manifest canonical hash.
    pub manifest_hash: ArtifactHash,
    /// Manifest serialized bytes.
    pub manifest_bytes: u64,
    /// Commit time.
    pub committed_at: Timestamp,
}

/// Versioned namespace export metadata document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheExportDocument {
    /// Export format version.
    pub version: u32,
    /// Export time.
    pub exported_at: Timestamp,
    /// Namespace record.
    pub namespace: CacheNamespaceRecord,
    /// Manifests exported.
    pub manifests: Vec<CacheExportManifest>,
    /// Chunk metadata records exported.
    pub chunks: Vec<ChunkRecord>,
    /// Variant metadata records exported.
    pub variants: Vec<NarVariant>,
    /// Pins exported.
    pub pins: Vec<CachePin>,
    /// Conflicts exported.
    pub conflicts: Vec<CacheConflictRecord>,
    /// Tombstones exported.
    pub tombstones: Vec<CacheTombstone>,
    /// Usage metrics exported.
    pub metrics: CacheMetrics,
}

/// Result of a native cache push for one store path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePushOutcome {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Store path pushed.
    pub store_path: String,
    /// Manifest hash.
    pub manifest_hash: ArtifactHash,
    /// NAR hash.
    pub nar_hash: NixSha256,
    /// Raw NAR size.
    pub nar_size: u64,
    /// Chunk count.
    pub chunks_total: u64,
    /// Chunks newly written.
    pub chunks_written: u64,
    /// Chunks reused/deduplicated.
    pub chunks_deduplicated: u64,
    /// Bytes stored (encoded).
    pub bytes_stored: u64,
    /// Bytes deduplicated.
    pub bytes_deduplicated: u64,
    /// Nix signatures emitted for the path.
    #[serde(default)]
    pub signatures: Vec<String>,
    /// Whether the path was already present with the same NAR hash.
    pub idempotent: bool,
}

/// Result of pin/unpin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePinReport {
    /// Namespace.
    pub namespace: CacheNamespace,
    /// Pin records created (create) or removed (unpin).
    #[serde(default)]
    pub pins: Vec<CachePin>,
    /// Number removed.
    pub removed: u64,
}

/// Result of exporting/uploading a NAR into a transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheIngestResult {
    /// Transaction id.
    pub transaction_id: Uuid,
    /// Raw NAR hash computed.
    pub nar_hash: NixSha256,
    /// Raw NAR size computed.
    pub nar_size: u64,
    /// Ordered chunks.
    pub chunks: Vec<NarChunk>,
    /// Chunk metadata records with encodings.
    pub chunk_records: Vec<ChunkRecord>,
    /// Stored manifest bytes.
    pub manifest_bytes: u64,
    /// Chunk count.
    pub chunks_total: u64,
    /// Chunks newly written.
    pub chunks_written: u64,
    /// Chunks deduplicated.
    pub chunks_deduplicated: u64,
    /// Bytes stored.
    pub bytes_stored: u64,
    /// Bytes deduplicated.
    pub bytes_deduplicated: u64,
    /// Encoded hashes newly written by this ingest.
    pub new_encodings: Vec<ArtifactHash>,
    /// Whether a complete NAR stream was verified (PoP evidence).
    pub full_nar_verified: bool,
}

// Re-exported for callers building manifest signatures without extra imports.
pub use crate::cache::nix::{NarInfo as CacheNarInfo, NixCacheInfo};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn namespace() -> CacheNamespace {
        CacheNamespace::parse("acme-prod").unwrap()
    }

    fn sample_manifest() -> CacheManifest {
        CacheManifest::new(
            namespace(),
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            NixSha256::of_bytes(b"nar"),
            3,
            ChunkingSpec {
                min: 64,
                avg: 128,
                max: 512,
            },
            vec![NarChunk {
                content_hash: ArtifactHash::of_bytes(b"nar"),
                offset: 0,
                raw_len: 3,
            }],
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base".into()],
            None,
            None,
            Vec::new(),
            CacheProvenance::default(),
            from_unix_secs(1_700_000_000),
        )
    }

    #[test]
    fn chunking_spec_roundtrips_and_validates() {
        let spec = ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        };
        assert_eq!(spec.id(), "fastcdc-v1:64/128/512");
        assert_eq!(ChunkingSpec::parse(&spec.id()).unwrap(), spec);
        assert!(ChunkingSpec::parse("fastcdc-v2:64/128/512").is_err());
        assert!(ChunkingSpec {
            min: 128,
            avg: 64,
            max: 512
        }
        .validate()
        .is_err());
        assert!(ChunkingSpec {
            min: 64,
            avg: 100,
            max: 512
        }
        .validate()
        .is_err());
    }

    #[test]
    fn manifest_validates_signs_and_builds_narinfo() {
        let mut manifest = sample_manifest();
        let limits = CacheLimits::default();
        manifest.validate(&limits).unwrap();
        manifest.deriver = Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root.drv".into());
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        manifest.sign(&key).unwrap();
        manifest.validate(&limits).unwrap();
        assert_eq!(
            manifest.manifest_hash().unwrap(),
            ArtifactHash::of_bytes(&manifest.canonical_bytes().unwrap())
        );
        let variant = NarVariant {
            nar_hash: manifest.nar_hash,
            compression: CacheCompression::None,
            level: None,
            file_hash: manifest.nar_hash,
            file_size: 3,
            chunks: vec![NarVariantChunk {
                raw_offset: 0,
                raw_len: 3,
                encoded_offset: 0,
                encoded_len: 3,
            }],
            url: "nar/abc.nar".into(),
            created_at: manifest.created_at,
        };
        let info = manifest.narinfo(&variant, Vec::new(), &limits).unwrap();
        assert_eq!(
            info.references,
            vec!["0123456789abcdfghijklmnpqrsvwxyz-base"]
        );
        assert_eq!(
            info.deriver.as_deref(),
            Some("0123456789abcdfghijklmnpqrsvwxyz-root.drv")
        );
        assert!(info
            .render()
            .contains("Deriver: 0123456789abcdfghijklmnpqrsvwxyz-root.drv\n"));
        assert_eq!(info.compression, CacheCompression::None);
        assert_eq!(
            info.render()
                .lines()
                .filter(|l| l.starts_with("Sig:"))
                .count(),
            0
        );
    }

    #[test]
    fn manifest_rejects_bad_chunk_layout_and_tampered_signature() {
        let limits = CacheLimits::default();
        let mut manifest = sample_manifest();
        manifest.chunks[0].offset = 1;
        assert!(manifest.validate(&limits).is_err());
        let mut manifest = sample_manifest();
        manifest.nar_size = 4;
        assert!(manifest.validate(&limits).is_err());
        let mut manifest = sample_manifest();
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        manifest.sign(&key).unwrap();
        manifest.deriver = Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-deriver.drv".into());
        assert!(matches!(
            manifest.validate(&limits).unwrap_err(),
            ArtifactError::SignatureInvalid(_)
        ));
    }

    #[test]
    fn trust_policy_enforces_manifest_nix_signature_and_builder_policy() {
        let mut manifest = sample_manifest();
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        manifest.sign(&key).unwrap();
        let mut policy = CacheTrustPolicy {
            trusted_builders: vec![key.node_id()],
            ..CacheTrustPolicy::default()
        };
        policy.verify_manifest(&manifest).unwrap();
        manifest.provenance.builder_node_id =
            Some(NodeKeypair::from_secret_bytes([8; 32]).node_id());
        assert!(policy.verify_manifest(&manifest).is_err());
        manifest.ca = Some("fixed:sha256:abc".into());
        policy.verify_nix_signatures(&manifest).unwrap();
        manifest.ca = None;
        assert!(policy.verify_nix_signatures(&manifest).is_err());
        policy.allow_unsigned = true;
        policy.verify_nix_signatures(&manifest).unwrap();
    }

    #[test]
    fn pins_expire_fail_closed_and_tombstones_validate() {
        let now = from_unix_secs(100);
        let pin = CachePin {
            id: Uuid::new_v4(),
            namespace: namespace(),
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure: true,
            owner: "alice".into(),
            kind: CachePinKind::Manual,
            created_at: now,
            expires_at: Some(from_unix_secs(200)),
            correlation_id: None,
        };
        pin.validate().unwrap();
        assert!(!pin.is_expired(from_unix_secs(199)));
        assert!(pin.is_expired(from_unix_secs(200)));
        let tombstone = CacheTombstone {
            id: Uuid::new_v4(),
            namespace: namespace(),
            store_path: Some(pin.store_path.clone()),
            manifest_hash: None,
            reason: "delete".into(),
            deleted_at: now,
            correlation_id: None,
        };
        tombstone.validate().unwrap();
    }

    #[test]
    fn normalization_objects_validate_offsets_and_quotas() {
        let record = ChunkRecord {
            content_hash: ArtifactHash::of_bytes(b"abc"),
            raw_len: 3,
            encodings: vec![ChunkEncoding {
                codec: CacheCompression::Zstd,
                level: Some(3),
                encoded_hash: ArtifactHash::of_bytes(b"z"),
                raw_len: 3,
                encoded_len: 1,
            }],
        };
        record.validate().unwrap();
        assert_eq!(record.stored_bytes(), 1);
        let quota = CacheQuota {
            max_bytes: 10,
            max_manifests: 1,
            max_chunks: 1,
            max_pins: 1,
        };
        quota.check_bytes(9, 1).unwrap();
        assert!(quota.check_bytes(9, 2).is_err());
        let usage = CacheUsageEvent {
            namespace: namespace(),
            operation: CacheUsageOperation::Upload,
            bytes_in: 10,
            bytes_out: 0,
            bytes_deduplicated: 4,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: 1,
            chunks: 2,
            chunks_written: 2,
            chunks_deduplicated: 0,
            correlation_id: Some("corr-1".into()),
            actor: Some("ci".into()),
            at: from_unix_secs(100),
        };
        usage.validate().unwrap();
    }
}

/// Active store-path manifest entry held in the metadata index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoredManifestEntry {
    /// Canonical manifest.
    pub manifest: CacheManifest,
    /// Canonical manifest bytes hash.
    pub manifest_hash: ArtifactHash,
    /// Serialized manifest byte size.
    pub manifest_bytes: u64,
    /// Commit time.
    pub committed_at: Timestamp,
}

/// Outcome status of a commit attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheCommitStatus {
    /// New manifest committed.
    Committed,
    /// Same store path and NAR hash already active; no change.
    Idempotent,
    /// Same store path with a different NAR hash was rejected/quarantined.
    Conflict,
}

/// Input for the atomic upload commit transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheUploadCommit {
    /// Upload transaction to close, when one was created.
    pub transaction_id: Option<Uuid>,
    /// Candidate manifest.
    pub manifest: CacheManifest,
    /// Canonical manifest bytes hash.
    pub manifest_hash: ArtifactHash,
    /// Serialized manifest length.
    pub manifest_bytes: u64,
    /// Chunk metadata records touched by this upload.
    pub chunks: Vec<ChunkRecord>,
    /// Additive usage metrics.
    pub metrics_delta: CacheMetrics,
    /// Actor and correlation context for conflict records.
    pub actor: Option<String>,
    /// Correlation id for conflict records.
    pub correlation_id: Option<String>,
    /// Whether a conflict should quarantine the incoming manifest.
    pub quarantine_conflict: bool,
    /// Commit time.
    pub at: Timestamp,
}

/// Result of an atomic upload commit transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheCommitOutcome {
    /// Commit status.
    pub status: CacheCommitStatus,
    /// Active entry on commit/idempotent.
    pub entry: Option<StoredManifestEntry>,
    /// Conflict record on conflict.
    pub conflict: Option<CacheConflictRecord>,
    /// Stored manifest bytes.
    pub manifest_bytes: u64,
    /// Newly stored chunk bytes.
    pub bytes_stored: u64,
    /// Deduplicated bytes.
    pub bytes_deduplicated: u64,
    /// Chunks newly recorded.
    pub chunks_written: u64,
    /// Chunks deduplicated.
    pub chunks_deduplicated: u64,
}

/// Input for atomic GC metadata commit (commit-before-delete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheGcCommitRequest {
    /// Namespace being collected.
    pub namespace: CacheNamespace,
    /// Plan to commit (only non-dry-run).
    pub plan: CacheGcPlan,
    /// Commit time.
    pub at: Timestamp,
}

/// Result of an atomic GC metadata commit; physical objects are deleted only
/// after this returns successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheGcCommitOutcome {
    /// Manifests removed from metadata.
    pub manifests_removed: u64,
    /// Chunk metadata records removed.
    pub chunks_removed: u64,
    /// Variants removed from metadata.
    pub variants_removed: Vec<NarVariant>,
    /// Manifest objects to delete from storage.
    pub manifest_objects: Vec<ArtifactHash>,
    /// Encoded chunk files to delete from storage (shared-pool safe).
    pub physical_encodings: Vec<ChunkEncoding>,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
}

/// Input for atomic deletion/tombstone commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDeleteCommitRequest {
    /// Namespace affected.
    pub namespace: CacheNamespace,
    /// Delete the whole namespace when true.
    pub delete_namespace: bool,
    /// Store paths to delete when scoped.
    pub store_paths: Vec<String>,
    /// Tombstones to record atomically.
    pub tombstones: Vec<CacheTombstone>,
    /// Commit time.
    pub at: Timestamp,
}

/// Result of atomic deletion/tombstone commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDeleteCommitOutcome {
    /// Whether the namespace record itself was deleted.
    pub namespace_deleted: bool,
    /// Deleted store paths.
    pub paths_deleted: Vec<String>,
    /// Manifests removed.
    pub manifests_removed: u64,
    /// Chunk metadata records removed.
    pub chunks_removed: u64,
    /// Manifest objects to delete.
    pub manifest_objects: Vec<ArtifactHash>,
    /// Encoded chunk files to delete (shared-pool safe).
    pub physical_encodings: Vec<ChunkEncoding>,
    /// Variants to delete.
    pub variants_removed: Vec<NarVariant>,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
    /// Tombstone ids recorded.
    pub tombstones: Vec<Uuid>,
}

/// Input for atomic index rebuild replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheIndexRebuild {
    /// Namespace being rebuilt.
    pub namespace: CacheNamespace,
    /// Reset namespace manifests/chunks/variants before inserting.
    pub reset: bool,
    /// Manifests recovered from storage.
    pub manifests: Vec<StoredManifestEntry>,
    /// Chunk records recovered from storage.
    pub chunks: Vec<ChunkRecord>,
}

/// Rebuild outcome from the index port.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheIndexRebuildOutcome {
    /// Manifests inserted.
    pub manifests_recovered: u64,
    /// Chunks inserted.
    pub chunks_recovered: u64,
}

/// Input for durable namespace export metadata write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheBackupExport {
    /// Namespace being exported.
    pub namespace: CacheNamespace,
    /// Chunk pool mode.
    pub chunk_pool: ChunkPoolMode,
    /// Destination directory path.
    pub destination: std::path::PathBuf,
    /// Export metadata document (serialized by engine).
    pub document: Vec<u8>,
    /// Manifest object hashes to copy.
    pub manifest_hashes: Vec<ArtifactHash>,
    /// Chunk encodings to copy.
    pub chunk_encodings: Vec<ChunkEncoding>,
    /// Variants to copy.
    pub variants: Vec<NarVariant>,
}

/// Result of a durable export write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheBackupExportOutcome {
    /// Manifests copied.
    pub manifests: u64,
    /// Chunks copied.
    pub chunks: u64,
    /// Variants copied.
    pub variants: u64,
    /// Total bytes copied.
    pub bytes: u64,
}
