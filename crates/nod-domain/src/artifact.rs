//! Content-addressed artifact manifests, chunking and Nix store metadata.
//!
//! Artifacts are described by a canonical, signed [`ArtifactManifest`]. The
//! manifest is transport-neutral: hashes are BLAKE3-256 content hashes, chunk
//! descriptors are contiguous and bounded, and optional Nix closure metadata
//! carries store paths, references, NAR hashes and Nix signatures. Secret
//! material is never part of a manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::Engine as _;
use ed25519_dalek::{Signature as DalekSignature, Verifier, VerifyingKey};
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
/// Default maximum Nix closure path count per manifest.
pub const DEFAULT_MAX_CLOSURE_PATHS: usize = 100_000;
/// Default maximum canonical manifest size (64 MiB).
pub const DEFAULT_MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

const NIX_BASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
const MAX_METADATA_ENTRIES: usize = 64;
const MAX_METADATA_KEY_BYTES: usize = 128;
const MAX_METADATA_VALUE_BYTES: usize = 1024;
const MAX_ARTIFACT_ID_BYTES: usize = 128;

/// Artifact validation, verification, transfer and import failures.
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
    /// A Nix store path is malformed or contains traversal.
    #[error("invalid Nix store path: {0}")]
    InvalidStorePath(String),
    /// A manifest or NAR attempted path traversal.
    #[error("path traversal rejected: {0}")]
    PathTraversal(String),
    /// A Nix closure is incomplete or does not match its metadata.
    #[error("Nix closure incomplete: {0}")]
    ClosureIncomplete(String),
    /// Manifest signature is missing or invalid.
    #[error("artifact manifest signature invalid: {0}")]
    SignatureInvalid(String),
    /// Serving node is not a configured trusted node.
    #[error("artifact serving node is not trusted: {0}")]
    UntrustedNode(String),
    /// Nix path signature is missing or not valid for a trusted key.
    #[error("Nix store path signature not trusted: {0}")]
    UntrustedNixSignature(String),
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
}

impl ArtifactError {
    /// Stable machine code for the error class.
    pub fn code(&self) -> &'static str {
        match self {
            ArtifactError::InvalidInput(_) => "artifact.invalid",
            ArtifactError::LimitExceeded(_) => "artifact.limit",
            ArtifactError::InvalidHash { .. } => "artifact.invalid_hash",
            ArtifactError::InvalidStorePath(_) | ArtifactError::PathTraversal(_) => "artifact.path",
            ArtifactError::ClosureIncomplete(_) => "artifact.closure",
            ArtifactError::SignatureInvalid(_) | ArtifactError::UntrustedNode(_) => {
                "artifact.trust"
            }
            ArtifactError::UntrustedNixSignature(_) => "artifact.trust.nix",
            ArtifactError::HashMismatch { .. } => "artifact.hash_mismatch",
            ArtifactError::DiskSpace { .. } => "artifact.disk_space",
            ArtifactError::Cancelled => "artifact.cancelled",
            ArtifactError::NotFound(_) => "artifact.not_found",
            ArtifactError::Unavailable(_) => "artifact.unavailable",
            ArtifactError::Conflict(_) => "artifact.conflict",
            ArtifactError::Io(_) => "artifact.io",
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

    /// Lowercase hex encoding.
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in self.0 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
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
        f.debug_tuple("ArtifactHash").field(&self.to_hex()).finish()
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
/// The core understands `generic` and `nix_store_closure`; other validated
/// kind ids are carried through manifests and validated by the consuming
/// adapter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ArtifactKind(String);

impl ArtifactKind {
    /// Opaque content-addressed payload.
    pub fn generic() -> Self {
        Self("generic".into())
    }

    /// A Nix store closure exported as a Nix export stream.
    pub fn nix_store_closure() -> Self {
        Self("nix_store_closure".into())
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
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
    /// Maximum closure paths.
    pub max_closure_paths: usize,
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
            max_closure_paths: DEFAULT_MAX_CLOSURE_PATHS,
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

/// One Nix store path in an artifact closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactNixPath {
    /// Full store path (`/nix/store/<hash>-<name>`).
    pub path: String,
    /// Direct references of the store path, sorted and unique.
    #[serde(default)]
    pub references: Vec<String>,
    /// Store derivation that produced the path, when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// NAR hash (`sha256-<base64>`) recorded by Nix.
    #[serde(default)]
    pub nar_hash: Option<String>,
    /// NAR size in bytes recorded by Nix.
    #[serde(default)]
    pub nar_size: Option<u64>,
    /// Nix signatures (`<key-name>:<base64>`).
    #[serde(default)]
    pub signatures: Vec<String>,
    /// Whether Nix considers the path content-addressed (inherently trusted).
    #[serde(default)]
    pub content_addressed: bool,
}

/// Nix store closure metadata carried by a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactNixMetadata {
    /// Root store path of the closure.
    pub root: String,
    /// Every path in the closure, sorted by path, including the root.
    pub paths: Vec<ArtifactNixPath>,
}

impl ArtifactNixMetadata {
    /// Looks up one closure path.
    pub fn path(&self, path: &str) -> Option<&ArtifactNixPath> {
        self.paths.iter().find(|entry| entry.path == path)
    }

    /// Sorted list of closure path strings.
    pub fn closure_paths(&self) -> Vec<String> {
        self.paths.iter().map(|entry| entry.path.clone()).collect()
    }
}

/// Canonical, signed artifact manifest.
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
    /// Root Nix store path, when the artifact is a Nix store closure.
    #[serde(default)]
    pub nix_store_path: Option<String>,
    /// Nix closure metadata, when the artifact is a Nix store closure.
    #[serde(default)]
    pub nix: Option<ArtifactNixMetadata>,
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

    /// Validates structure, bounds, Nix closure completeness and metadata.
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
        if let Some(root) = &self.nix_store_path {
            validate_nix_store_path(root)?;
        }
        if let Some(nix) = &self.nix {
            validate_nix_metadata(nix, limits)?;
            if let Some(root) = &self.nix_store_path {
                if root != &nix.root {
                    return Err(ArtifactError::InvalidInput(
                        "nix_store_path does not match nix.root".into(),
                    ));
                }
            }
        }
        if self.kind == ArtifactKind::nix_store_closure() {
            let nix = self.nix.as_ref().ok_or_else(|| {
                ArtifactError::ClosureIncomplete(
                    "Nix store closure manifest requires Nix metadata".into(),
                )
            })?;
            if self.nix_store_path.as_deref() != Some(nix.root.as_str()) {
                return Err(ArtifactError::ClosureIncomplete(
                    "Nix store closure manifest requires nix_store_path equal to the closure root"
                        .into(),
                ));
            }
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

    /// Closure path strings, when Nix metadata is present.
    pub fn closure_paths(&self) -> Vec<String> {
        self.nix
            .as_ref()
            .map(ArtifactNixMetadata::closure_paths)
            .unwrap_or_default()
    }
}

/// Trust configuration used when pulling or importing artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactTrustPolicy {
    /// Trusted serving node identities (empty denies all signed pulls).
    pub trusted_nodes: Vec<NodeId>,
    /// Trusted Nix public keys (`<name>:<base64>`).
    pub trusted_nix_public_keys: Vec<String>,
    /// Require a valid manifest signature by a trusted node.
    pub require_manifest_signature: bool,
    /// Require every non-content-addressed Nix path to have a trusted signature.
    pub require_nix_signatures: bool,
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

    /// Verifies Nix path signatures and content-addressed trust.
    pub fn verify_nix_metadata(&self, manifest: &ArtifactManifest) -> Result<(), ArtifactError> {
        if !self.require_nix_signatures {
            return Ok(());
        }
        let Some(nix) = &manifest.nix else {
            return Ok(());
        };
        let trusted = parse_trusted_nix_keys(&self.trusted_nix_public_keys)?;
        for entry in &nix.paths {
            if entry.content_addressed {
                continue;
            }
            let fingerprint = nix_path_fingerprint(entry)?;
            let mut verified = false;
            for signature in &entry.signatures {
                let (name, signature_bytes) = parse_nix_signature(signature)?;
                for (trusted_name, public_key) in &trusted {
                    if trusted_name != &name {
                        continue;
                    }
                    let Ok(key) = VerifyingKey::from_bytes(public_key) else {
                        continue;
                    };
                    let signature = DalekSignature::from_bytes(&signature_bytes);
                    if key.verify(fingerprint.as_bytes(), &signature).is_ok() {
                        verified = true;
                        break;
                    }
                }
                if verified {
                    break;
                }
            }
            if !verified {
                return Err(ArtifactError::UntrustedNixSignature(entry.path.clone()));
            }
        }
        Ok(())
    }
}

/// Progress event emitted by artifact transfers and imports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactProgress {
    /// Phase label (`export`, `chunk`, `fetch`, `verify`, `import`, `gc-root`, ...).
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

/// Import result returned by a Nix store adapter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactImportReport {
    /// Root store path imported.
    pub root: String,
    /// Paths registered/verified in the closure.
    pub imported_paths: Vec<String>,
    /// GC root link created for the root path.
    #[serde(default)]
    pub gc_root: Option<String>,
    /// Whether the root path was already present and valid before import.
    #[serde(default)]
    pub already_present: bool,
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
    /// Root Nix store path, when the artifact is a Nix closure.
    #[serde(default)]
    pub nix_store_path: Option<String>,
    /// Closure paths, when the artifact is a Nix closure.
    #[serde(default)]
    pub closure_paths: Vec<String>,
    /// Total chunks in the manifest.
    pub chunks_total: u32,
    /// Chunks fetched over the network.
    pub chunks_downloaded: u32,
    /// Chunks reused from the local cache.
    pub chunks_deduplicated: u32,
    /// Payload bytes downloaded.
    pub bytes_downloaded: u64,
    /// GC root link created for the root path.
    #[serde(default)]
    pub gc_root: Option<String>,
    /// Paths imported or verified in the Nix store.
    #[serde(default)]
    pub imported_paths: Vec<String>,
    /// Whether the root was already present before import.
    #[serde(default)]
    pub already_present: bool,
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
    /// Root Nix store path, when present.
    #[serde(default)]
    pub nix_store_path: Option<String>,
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

/// Validates a Nix store path (`/nix/store/<32 nix-base32>-<name>`).
pub fn validate_nix_store_path(value: &str) -> Result<(), ArtifactError> {
    if value.contains('\0') || value.chars().any(char::is_control) {
        return Err(ArtifactError::InvalidStorePath(
            "store path contains control characters".into(),
        ));
    }
    if value.contains("..") || value.contains('\\') {
        return Err(ArtifactError::PathTraversal(value.to_string()));
    }
    let Some(rest) = value.strip_prefix("/nix/store/") else {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` is not under /nix/store"
        )));
    };
    if rest.contains('/') {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` must name a single store path"
        )));
    }
    let Some((hash_part, name)) = rest.split_once('-') else {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` is missing the name separator"
        )));
    };
    if hash_part.len() != 32 {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` has an invalid hash part length"
        )));
    }
    if !hash_part
        .bytes()
        .all(|byte| NIX_BASE32_ALPHABET.contains(&byte))
    {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` has an invalid hash part"
        )));
    }
    if name.is_empty() || name.len() > 211 || name == "." || name == ".." {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` has an invalid name"
        )));
    }
    if !name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
    }) {
        return Err(ArtifactError::InvalidStorePath(format!(
            "`{value}` has an invalid name character"
        )));
    }
    Ok(())
}

/// Validates Nix closure metadata and closure completeness.
pub fn validate_nix_metadata(
    nix: &ArtifactNixMetadata,
    limits: &ArtifactLimits,
) -> Result<(), ArtifactError> {
    validate_nix_store_path(&nix.root)?;
    if nix.paths.is_empty() {
        return Err(ArtifactError::ClosureIncomplete(
            "Nix closure contains no paths".into(),
        ));
    }
    if nix.paths.len() > limits.max_closure_paths {
        return Err(ArtifactError::LimitExceeded(format!(
            "Nix closure has {} paths, maximum is {}",
            nix.paths.len(),
            limits.max_closure_paths
        )));
    }
    let mut set = BTreeSet::new();
    let mut previous: Option<&str> = None;
    for entry in &nix.paths {
        validate_nix_store_path(&entry.path)?;
        if let Some(previous) = previous {
            if entry.path.as_str() <= previous {
                return Err(ArtifactError::InvalidInput(
                    "Nix closure paths must be sorted and unique".into(),
                ));
            }
        }
        previous = Some(entry.path.as_str());
        set.insert(entry.path.as_str());
        if let Some(deriver) = &entry.deriver {
            validate_nix_store_path(deriver)?;
        }
        let mut previous_ref: Option<&str> = None;
        for reference in &entry.references {
            validate_nix_store_path(reference)?;
            if let Some(previous_ref) = previous_ref {
                if reference.as_str() <= previous_ref {
                    return Err(ArtifactError::InvalidInput(
                        "Nix path references must be sorted and unique".into(),
                    ));
                }
            }
            previous_ref = Some(reference.as_str());
        }
        if let Some(nar_hash) = &entry.nar_hash {
            decode_nix_sha256(nar_hash)?;
        } else {
            return Err(ArtifactError::InvalidInput(format!(
                "Nix path `{}` is missing nar_hash",
                entry.path
            )));
        }
        if entry.nar_size.is_none() {
            return Err(ArtifactError::InvalidInput(format!(
                "Nix path `{}` is missing nar_size",
                entry.path
            )));
        }
        for signature in &entry.signatures {
            parse_nix_signature(signature)?;
        }
    }
    if !set.contains(nix.root.as_str()) {
        return Err(ArtifactError::ClosureIncomplete(format!(
            "root `{}` is not part of the closure",
            nix.root
        )));
    }
    for entry in &nix.paths {
        for reference in &entry.references {
            if !set.contains(reference.as_str()) {
                return Err(ArtifactError::ClosureIncomplete(format!(
                    "path `{}` references `{reference}` which is missing from the closure",
                    entry.path
                )));
            }
        }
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

/// Decodes a Nix `sha256-<base64>` hash into raw bytes.
pub fn decode_nix_sha256(value: &str) -> Result<[u8; 32], ArtifactError> {
    let encoded = value.strip_prefix("sha256-").ok_or_else(|| {
        ArtifactError::InvalidInput(format!("`{value}` is not a sha256 NAR hash"))
    })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| ArtifactError::InvalidInput(format!("`{value}` is not valid base64")))?;
    bytes
        .try_into()
        .map_err(|_| ArtifactError::InvalidInput(format!("`{value}` is not a 32-byte sha256 hash")))
}

/// Encodes bytes using Nix's base32 alphabet and ordering.
pub fn nix_base32_encode(bytes: &[u8]) -> String {
    let len = (bytes.len() * 8).div_ceil(5);
    let mut out = vec![b'0'; len];
    for (n, slot) in out.iter_mut().enumerate() {
        let bit = n * 5;
        let index = bit / 8;
        let shift = bit % 8;
        let low = u16::from(bytes[index]) >> shift;
        let high = if shift > 0 && index + 1 < bytes.len() {
            u16::from(bytes[index + 1]) << (8 - shift)
        } else {
            0
        };
        *slot = NIX_BASE32_ALPHABET[((low | high) & 0x1f) as usize];
    }
    out.reverse();
    String::from_utf8(out).expect("Nix base32 alphabet is ASCII")
}

/// Parses a Nix signature `<key-name>:<base64>` into its parts.
pub fn parse_nix_signature(value: &str) -> Result<(String, [u8; 64]), ArtifactError> {
    let (name, encoded) = value.split_once(':').ok_or_else(|| {
        ArtifactError::InvalidInput("Nix signature must be `<name>:<base64>`".into())
    })?;
    validate_nix_key_name(name)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| ArtifactError::InvalidInput("Nix signature is not valid base64".into()))?;
    let bytes: [u8; 64] = bytes
        .try_into()
        .map_err(|_| ArtifactError::InvalidInput("Nix signature must contain 64 bytes".into()))?;
    Ok((name.to_string(), bytes))
}

/// Parses a Nix public key `<key-name>:<base64>` into its parts.
pub fn parse_nix_public_key(value: &str) -> Result<(String, [u8; 32]), ArtifactError> {
    let (name, encoded) = value.split_once(':').ok_or_else(|| {
        ArtifactError::InvalidInput("Nix public key must be `<name>:<base64>`".into())
    })?;
    validate_nix_key_name(name)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| ArtifactError::InvalidInput("Nix public key is not valid base64".into()))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| ArtifactError::InvalidInput("Nix public key must contain 32 bytes".into()))?;
    Ok((name.to_string(), bytes))
}

fn parse_trusted_nix_keys(values: &[String]) -> Result<Vec<(String, [u8; 32])>, ArtifactError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for value in values {
        let (name, key) = parse_nix_public_key(value)?;
        if !seen.insert(name.clone()) {
            return Err(ArtifactError::InvalidInput(format!(
                "duplicate trusted Nix public key `{name}`"
            )));
        }
        out.push((name, key));
    }
    Ok(out)
}

fn validate_nix_key_name(name: &str) -> Result<(), ArtifactError> {
    if name.is_empty() || name.len() > 128 {
        return Err(ArtifactError::InvalidInput(
            "Nix key name must be 1..=128 characters".into(),
        ));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(ArtifactError::InvalidInput(
            "Nix key name contains invalid characters".into(),
        ));
    }
    Ok(())
}

/// Computes the Nix path fingerprint used for signature verification.
pub fn nix_path_fingerprint(entry: &ArtifactNixPath) -> Result<String, ArtifactError> {
    validate_nix_store_path(&entry.path)?;
    let nar_hash = entry
        .nar_hash
        .as_deref()
        .ok_or_else(|| ArtifactError::InvalidInput("Nix path is missing nar_hash".into()))?;
    let digest = decode_nix_sha256(nar_hash)?;
    let nar_size = entry
        .nar_size
        .ok_or_else(|| ArtifactError::InvalidInput("Nix path is missing nar_size".into()))?;
    let references = entry.references.join(",");
    Ok(format!(
        "1;{};sha256:{};{};{}",
        entry.path,
        nix_base32_encode(&digest),
        nar_size,
        references
    ))
}

/// Computes a deterministic artifact id from a store path.
pub fn artifact_id_for_store_path(path: &str) -> Result<String, ArtifactError> {
    validate_nix_store_path(path)?;
    let name = path
        .strip_prefix("/nix/store/")
        .and_then(|rest| rest.split_once('-'))
        .map(|(_, name)| name)
        .unwrap_or("artifact");
    let mut id = String::from("nix-");
    for ch in name.chars() {
        if id.len() >= MAX_ARTIFACT_ID_BYTES {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            id.push(ch);
        } else {
            id.push('_');
        }
    }
    Ok(id)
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
    nix: Option<ArtifactNixMetadata>,
    serving_node_id: NodeId,
) -> ArtifactManifest {
    let nix_store_path = nix.as_ref().map(|value| value.root.clone());
    ArtifactManifest {
        artifact_id: artifact_id.into(),
        version: ARTIFACT_MANIFEST_VERSION,
        kind,
        content_hash,
        size_bytes,
        chunks,
        nix_store_path,
        nix,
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

    fn key() -> NodeKeypair {
        NodeKeypair::from_secret_bytes([7; 32])
    }

    fn nix_path(path: &str) -> ArtifactNixPath {
        ArtifactNixPath {
            path: path.to_string(),
            references: Vec::new(),
            deriver: None,
            nar_hash: Some("sha256-HDfQGvQL4ugGkd48w99EN3ppmvuxfGjwgJZLL9Bx/BM=".into()),
            nar_size: Some(120),
            signatures: Vec::new(),
            content_addressed: true,
        }
    }

    fn manifest() -> ArtifactManifest {
        let hash = ArtifactHash::of_bytes(b"hello");
        let chunk = ArtifactChunk {
            index: 0,
            offset: 0,
            length: 5,
            hash,
        };
        ArtifactManifest {
            artifact_id: "artifact-1".into(),
            version: 1,
            kind: ArtifactKind::nix_store_closure(),
            content_hash: hash,
            size_bytes: 5,
            chunks: vec![chunk],
            nix_store_path: Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello".into()),
            nix: Some(ArtifactNixMetadata {
                root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello".into(),
                paths: vec![nix_path(
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello",
                )],
            }),
            serving_node_id: key().node_id(),
            manifest_signature: None,
            created_at: from_unix_secs(1_700_000_000),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn hashes_round_trip_and_reject_invalid_hex() {
        let hash = ArtifactHash::of_bytes(b"hello");
        let hex = hash.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(ArtifactHash::parse_hex(&hex).unwrap(), hash);
        assert!(ArtifactHash::parse_hex("not-hex").is_err());
        assert!(ArtifactHash::parse_hex(&hex.to_uppercase()).is_err());
    }

    #[test]
    fn nix_base32_matches_known_nix_hash() {
        let digest =
            decode_nix_sha256("sha256-tmPpiUGmIrM0Pic11z9BnM4xkqTIzJnNm9N4G+J05jw=").unwrap();
        assert_eq!(
            nix_base32_encode(&digest),
            "0g76fki1ny6kkg6rkk68lj933klw84zxfd977qsb68m6864yjqxn"
        );
    }

    #[test]
    fn manifest_validates_chunks_bounds_and_path_traversal() {
        let mut m = manifest();
        m.validate().unwrap();
        m.chunks[0].length = 6;
        assert!(m.validate().is_err());
        let mut m = manifest();
        m.chunks[0].hash = ArtifactHash::of_bytes(b"x");
        // Structural validation does not recompute content; chunk hash format is valid.
        m.validate().unwrap();
        let mut m = manifest();
        m.nix_store_path = Some("/nix/store/../../etc/passwd".into());
        assert!(matches!(
            m.validate(),
            Err(ArtifactError::PathTraversal(_)) | Err(ArtifactError::InvalidStorePath(_))
        ));
        let mut m = manifest();
        m.chunks[0].length = MAX_ARTIFACT_CHUNK_BYTES + 1;
        m.size_bytes = m.chunks[0].length;
        assert!(m.validate().is_err());
        let mut m = manifest();
        m.metadata.insert("api_token".into(), "secret".into());
        assert!(m.validate().is_err());
    }

    #[test]
    fn closure_completeness_rejects_missing_reference() {
        let mut m = manifest();
        let root = m.nix.as_ref().unwrap().root.clone();
        let path = m.nix.as_mut().unwrap().paths.get_mut(0).unwrap();
        path.references = vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing".into()];
        // Root reference target must exist in closure.
        assert!(matches!(
            m.validate(),
            Err(ArtifactError::ClosureIncomplete(_))
        ));
        let _ = root;
    }

    #[test]
    fn manifest_signing_round_trips_and_rejects_tampering() {
        let mut m = manifest();
        m.sign(&key()).unwrap();
        m.verify_signature().unwrap();
        let bytes = m.canonical_bytes().unwrap();
        let parsed = ArtifactManifest::parse_canonical(&bytes, 1024 * 1024).unwrap();
        assert_eq!(parsed, m);
        parsed.verify_signature().unwrap();
        let mut tampered = m;
        tampered.artifact_id = "other".into();
        assert!(tampered.verify_signature().is_err());
    }

    #[test]
    fn trust_policy_requires_trusted_node_and_signature() {
        let mut m = manifest();
        let policy = ArtifactTrustPolicy {
            trusted_nodes: vec![key().node_id()],
            trusted_nix_public_keys: Vec::new(),
            require_manifest_signature: true,
            require_nix_signatures: false,
        };
        assert!(matches!(
            policy.verify_manifest(&m),
            Err(ArtifactError::SignatureInvalid(_))
        ));
        m.sign(&key()).unwrap();
        policy.verify_manifest(&m).unwrap();
        let untrusted = ArtifactTrustPolicy {
            trusted_nodes: vec![NodeKeypair::from_secret_bytes([9; 32]).node_id()],
            ..policy.clone()
        };
        assert!(matches!(
            untrusted.verify_manifest(&m),
            Err(ArtifactError::UntrustedNode(_))
        ));
    }

    #[test]
    fn nix_signature_verification_matches_nix_fingerprint() {
        // Fixture generated with `nix store sign` for the path below.
        let entry = ArtifactNixPath {
            path: "/nix/store/fsai1hnjyv3dz3y7chhld5an3mwgbk3r-a.txt".into(),
            references: Vec::new(),
            deriver: None,
            nar_hash: Some("sha256-tmPpiUGmIrM0Pic11z9BnM4xkqTIzJnNm9N4G+J05jw=".into()),
            nar_size: Some(120),
            signatures: vec!["test-1:yQn+VeHC6OippPN7yU80oNhaZD7ebMDj78rPhqITaFtJvVlBaqApe24uawANfrC+H8Y+7I6C9jXIOS17o43wAQ==".into()],
            content_addressed: false,
        };
        let mut manifest = manifest();
        manifest.nix = Some(ArtifactNixMetadata {
            root: entry.path.clone(),
            paths: vec![entry],
        });
        manifest.nix_store_path = Some(manifest.nix.as_ref().unwrap().root.clone());
        manifest.validate().unwrap();
        let policy = ArtifactTrustPolicy {
            trusted_nodes: Vec::new(),
            trusted_nix_public_keys: vec![
                "test-1:kf/3r5vYY64hABj/d2AtfGT8vlwPtDWvdfgt+fXMSDg=".into()
            ],
            require_manifest_signature: false,
            require_nix_signatures: true,
        };
        policy.verify_nix_metadata(&manifest).unwrap();
        manifest.nix.as_mut().unwrap().paths[0].signatures = vec![format!(
            "test-1:{}",
            base64::engine::general_purpose::STANDARD.encode([0u8; 64])
        )];
        assert!(matches!(
            policy.verify_nix_metadata(&manifest),
            Err(ArtifactError::UntrustedNixSignature(_))
        ));
    }

    #[test]
    fn disk_space_and_cancellation_helpers() {
        assert!(ensure_disk_space(100, 100).is_ok());
        assert!(matches!(
            ensure_disk_space(100, 99),
            Err(ArtifactError::DiskSpace { .. })
        ));
        let cancel = ArtifactCancellation::new();
        assert!(cancel.check().is_ok());
        cancel.cancel();
        assert!(matches!(cancel.check(), Err(ArtifactError::Cancelled)));
    }

    #[test]
    fn source_resolution_accepts_iroh_and_http() {
        assert_eq!(
            ArtifactSource::resolve("nod-iroh:v1:abc", None)
                .unwrap()
                .transport,
            "iroh"
        );
        assert_eq!(
            ArtifactSource::resolve("http://127.0.0.1:8080", None)
                .unwrap()
                .transport,
            "http"
        );
        assert_eq!(
            ArtifactSource::resolve("custom://example", None)
                .unwrap()
                .transport,
            "custom"
        );
        assert!(ArtifactSource::resolve("", None).is_err());
    }
}
