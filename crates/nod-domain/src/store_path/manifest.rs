//! Shared canonical per-path store manifest, chunk descriptors and provenance.

use std::collections::BTreeSet;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::artifact::ArtifactHash;
use crate::cache::peer::CacheTier;
use crate::canonical::{
    canonical_json, canonical_json_without_fields, decode_canonical, JsonLimits,
};
use crate::identity::{NodeId, NodeKeypair, Signature};
use crate::store_path::error::StorePathError;
use crate::store_path::limits::{StorePathLimits, MIN_CANONICAL_NAR_CHUNK_BYTES};
use crate::store_path::path::{
    parse_nix_signature, store_path_fingerprint, validate_ca_field, validate_nix_store_path,
    NixSha256,
};
use crate::store_path::scope::StorePathScope;
use crate::time::Timestamp;

/// Supported store-path manifest version.
pub const STORE_PATH_MANIFEST_VERSION: u32 = 1;
/// Default canonical chunking identifier parameters.
pub const DEFAULT_CHUNKING_MIN: u32 = 64 * 1024;
/// Default average chunk size.
pub const DEFAULT_CHUNKING_AVG: u32 = 256 * 1024;
/// Default maximum chunk size.
pub const DEFAULT_CHUNKING_MAX: u32 = 1024 * 1024;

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
            min: DEFAULT_CHUNKING_MIN,
            avg: DEFAULT_CHUNKING_AVG,
            max: DEFAULT_CHUNKING_MAX,
        }
    }
}

impl ChunkingSpec {
    /// Validates FastCDC parameter relationships.
    pub fn validate(&self) -> Result<(), StorePathError> {
        if self.min < 64 {
            return Err(StorePathError::Invalid(
                "chunking min must be at least 64 bytes".into(),
            ));
        }
        if self.max > 1024 * 1024 {
            return Err(StorePathError::Limit(
                "chunking max must not exceed 1 MiB".into(),
            ));
        }
        if self.min > self.avg || self.avg > self.max {
            return Err(StorePathError::Invalid(
                "chunking requires min <= avg <= max".into(),
            ));
        }
        if !self.avg.is_power_of_two() {
            return Err(StorePathError::Invalid(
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
    pub fn parse(value: &str) -> Result<Self, StorePathError> {
        let rest = value.strip_prefix("fastcdc-v1:").ok_or_else(|| {
            StorePathError::Invalid(format!(
                "unsupported chunking algorithm in `{value}` (expected fastcdc-v1)"
            ))
        })?;
        let mut parts = rest.split('/');
        let min = parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or_else(|| StorePathError::Invalid("invalid chunking min".into()))?;
        let avg = parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or_else(|| StorePathError::Invalid("invalid chunking avg".into()))?;
        let max = parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or_else(|| StorePathError::Invalid("invalid chunking max".into()))?;
        if parts.next().is_some() {
            return Err(StorePathError::Invalid(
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

/// One contiguous raw NAR chunk descriptor in a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NarChunk {
    /// BLAKE3-256 hash of the raw chunk bytes.
    pub content_hash: ArtifactHash,
    /// Byte offset in the uncompressed NAR.
    pub offset: u64,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
}

impl NarChunk {
    /// Validates one chunk descriptor against the chunking spec and limits.
    pub fn validate(
        &self,
        spec: &ChunkingSpec,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError> {
        if self.raw_len == 0 {
            return Err(StorePathError::Invalid(
                "NAR chunk length must be greater than zero".into(),
            ));
        }
        if self.raw_len > u64::from(spec.max) {
            return Err(StorePathError::Limit(format!(
                "NAR chunk length {} exceeds chunking max {}",
                self.raw_len, spec.max
            )));
        }
        if self.raw_len > limits.normalized_chunk_bytes() {
            return Err(StorePathError::Limit(format!(
                "NAR chunk length {} exceeds limit {}",
                self.raw_len,
                limits.normalized_chunk_bytes()
            )));
        }
        Ok(())
    }
}

/// Non-secret provenance attached to a store-path manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathProvenance {
    /// Building node identity, when known (evidence only; never grants trust).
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
    /// Build/publication timestamp, when known.
    #[serde(default)]
    pub built_at: Option<Timestamp>,
    /// Source label (`local`, `http`, `cli`, ...).
    #[serde(default)]
    pub source: Option<String>,
    /// Additional small, non-secret metadata.
    #[serde(default)]
    pub metadata: std::collections::BTreeMap<String, String>,
}

impl StorePathProvenance {
    /// Validates labels, store paths, bounds and rejects secret-like keys.
    pub fn validate(&self) -> Result<(), StorePathError> {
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
            return Err(StorePathError::Limit(
                "provenance metadata exceeds 16 entries".into(),
            ));
        }
        for (key, value) in &self.metadata {
            validate_label("provenance.metadata key", key)?;
            if value.len() > 512 || value.chars().any(char::is_control) {
                return Err(StorePathError::Invalid(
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
                return Err(StorePathError::Invalid(format!(
                    "provenance metadata key `{key}` may carry secret material"
                )));
            }
        }
        Ok(())
    }
}

/// Validates a bounded token without whitespace or control characters.
pub fn validate_label(field: &str, value: &str) -> Result<(), StorePathError> {
    if value.is_empty()
        || value.len() > 128
        || value.trim() != value
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(StorePathError::Invalid(format!(
            "{field} must be a bounded token without whitespace"
        )));
    }
    Ok(())
}

/// Canonical, optionally node-signed per-path store manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathManifest {
    /// Manifest format version (must be [`STORE_PATH_MANIFEST_VERSION`]).
    pub version: u32,
    /// Full Nix store path (`/nix/store/<32 nix-base32>-<name>`).
    pub store_path: String,
    /// SHA-256 of the raw uncompressed NAR.
    pub nar_hash: NixSha256,
    /// Size of the raw uncompressed NAR in bytes.
    pub nar_size: u64,
    /// Versioned chunking identifier (`fastcdc-v1:<min>/<avg>/<max>`).
    pub chunking: String,
    /// Ordered contiguous raw NAR chunk descriptors.
    pub chunks: Vec<NarChunk>,
    /// Full referenced store paths, sorted and unique.
    #[serde(default)]
    pub references: Vec<String>,
    /// Deriver store path, when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// Nix CA field; `Some` indicates a content-addressed path.
    #[serde(default)]
    pub ca: Option<String>,
    /// Nix signatures preserved from uploaders/builders, sorted unique key names.
    #[serde(default)]
    pub sigs: Vec<String>,
    /// Non-secret provenance metadata.
    #[serde(default)]
    pub provenance: StorePathProvenance,
    /// Node identity that signs and serves the manifest.
    pub serving_node_id: NodeId,
    /// Ed25519 signature over canonical manifest bytes without this field.
    #[serde(default)]
    pub signature: Option<Signature>,
    /// Creation time.
    pub created_at: Timestamp,
}

/// Metadata queried from a local Nix store for one path.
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
    /// Validates metadata with default path limits.
    pub fn validate(&self) -> Result<(), StorePathError> {
        self.validate_with_limits(&StorePathLimits::default())
    }

    /// Validates metadata with configured limits.
    pub fn validate_with_limits(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        validate_nix_store_path(&self.store_path)?;
        if self.nar_size == 0 {
            return Err(StorePathError::Invalid(
                "store path metadata nar_size must be greater than zero".into(),
            ));
        }
        if limits.max_nar_bytes > 0 && self.nar_size > limits.max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "store path NAR size {} exceeds configured max_nar_bytes {}",
                self.nar_size, limits.max_nar_bytes
            )));
        }
        if self.references.len() > limits.max_references_per_path {
            return Err(StorePathError::Limit(format!(
                "store path references exceed {} per-path limit",
                limits.max_references_per_path
            )));
        }
        validate_reference_list(&self.references)?;
        if let Some(deriver) = &self.deriver {
            validate_nix_store_path(deriver)?;
        }
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
            crate::store_path::ca::verify_metadata_ca_static(self)?;
        }
        validate_sig_list(&self.signatures)?;
        Ok(())
    }

    /// Converts local metadata into a closure entry.
    pub fn to_closure_entry(&self) -> crate::store_path::closure::StoreClosureEntry {
        crate::store_path::closure::StoreClosureEntry {
            path: self.store_path.clone(),
            references: self.references.clone(),
            deriver: self.deriver.clone(),
            nar_hash: self.nar_hash,
            nar_size: self.nar_size,
            sigs: self.signatures.clone(),
            ca: self.ca.clone(),
            content_addressed: self.ca.is_some(),
        }
    }
}

/// Validates a sorted, unique list of full store path references.
pub fn validate_reference_list(references: &[String]) -> Result<(), StorePathError> {
    let mut previous: Option<&str> = None;
    for reference in references {
        validate_nix_store_path(reference)?;
        if let Some(previous) = previous {
            if reference.as_str() <= previous {
                return Err(StorePathError::Invalid(
                    "store path references must be sorted and unique".into(),
                ));
            }
        }
        previous = Some(reference.as_str());
    }
    Ok(())
}

/// Validates a sorted list of Nix signatures with unique key names.
pub fn validate_sig_list(sigs: &[String]) -> Result<(), StorePathError> {
    let mut names = BTreeSet::new();
    for signature in sigs {
        let (name, _) = parse_nix_signature(signature)?;
        if !names.insert(name) {
            return Err(StorePathError::Invalid(
                "Nix signatures contain duplicate key names".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct ManifestBaseFieldsView<'a> {
    version: u32,
    store_path: &'a str,
    nar_hash: NixSha256,
    nar_size: u64,
    chunking: &'a str,
    chunks: &'a [NarChunk],
    references: &'a [String],
    deriver: &'a Option<String>,
    ca: &'a Option<String>,
    sigs: &'a [String],
    provenance: &'a StorePathProvenance,
    serving_node_id: NodeId,
    signature: &'a Option<Signature>,
    created_at: Timestamp,
}

#[allow(clippy::too_many_arguments)]
fn canonical_manifest_base_bytes(
    version: u32,
    store_path: &str,
    nar_hash: NixSha256,
    nar_size: u64,
    chunking: &str,
    references: &[String],
    deriver: &Option<String>,
    ca: &Option<String>,
    sigs: &[String],
    provenance: &StorePathProvenance,
    serving_node_id: NodeId,
    signature: &Option<Signature>,
    created_at: Timestamp,
) -> Result<usize, StorePathError> {
    let view = ManifestBaseFieldsView {
        version,
        store_path,
        nar_hash,
        nar_size,
        chunking,
        chunks: &[],
        references,
        deriver,
        ca,
        sigs,
        provenance,
        serving_node_id,
        signature,
        created_at,
    };
    let bytes =
        canonical_json(&view).map_err(|error| StorePathError::Invalid(error.to_string()))?;
    Ok(bytes.len())
}

fn manifest_base_canonical_bytes(manifest: &StorePathManifest) -> Result<usize, StorePathError> {
    canonical_manifest_base_bytes(
        manifest.version,
        &manifest.store_path,
        manifest.nar_hash,
        manifest.nar_size,
        &manifest.chunking,
        &manifest.references,
        &manifest.deriver,
        &manifest.ca,
        &manifest.sigs,
        &manifest.provenance,
        manifest.serving_node_id,
        &manifest.signature,
        manifest.created_at,
    )
}

fn chunk_canonical_bytes(chunk: &NarChunk) -> Result<usize, StorePathError> {
    canonical_json(chunk)
        .map(|bytes| bytes.len())
        .map_err(|error| StorePathError::Invalid(error.to_string()))
}

fn add_chunk_bytes(
    total: &mut usize,
    chunk_bytes: usize,
    separator: bool,
    limit: usize,
) -> Result<(), StorePathError> {
    let next = total
        .checked_add(chunk_bytes)
        .and_then(|value| value.checked_add(usize::from(separator)))
        .ok_or_else(|| StorePathError::Limit("manifest size overflow".into()))?;
    if next > limit {
        return Err(StorePathError::Limit(format!(
            "manifest canonical size exceeds {limit} bytes"
        )));
    }
    *total = next;
    Ok(())
}

fn validate_manifest_chunk_budget(
    manifest: &StorePathManifest,
    limits: &StorePathLimits,
) -> Result<(), StorePathError> {
    if manifest.chunks.len() > limits.effective_max_chunks() {
        return Err(StorePathError::Limit(format!(
            "manifest has {} chunks, maximum is {}",
            manifest.chunks.len(),
            limits.effective_max_chunks()
        )));
    }
    let mut total = manifest_base_canonical_bytes(manifest)?;
    if total > limits.max_manifest_bytes {
        return Err(StorePathError::Limit(format!(
            "manifest canonical size exceeds {} bytes",
            limits.max_manifest_bytes
        )));
    }
    for (index, chunk) in manifest.chunks.iter().enumerate() {
        add_chunk_bytes(
            &mut total,
            chunk_canonical_bytes(chunk)?,
            index > 0,
            limits.max_manifest_bytes,
        )?;
    }
    Ok(())
}

impl StorePathManifest {
    /// Builds an unsigned manifest skeleton from local metadata and chunks.
    #[allow(clippy::too_many_arguments)]
    pub fn from_metadata(
        metadata: &StorePathMetadata,
        chunking: ChunkingSpec,
        chunks: Vec<NarChunk>,
        provenance: StorePathProvenance,
        serving_node_id: NodeId,
        created_at: Timestamp,
    ) -> Self {
        Self {
            version: STORE_PATH_MANIFEST_VERSION,
            store_path: metadata.store_path.clone(),
            nar_hash: metadata.nar_hash,
            nar_size: metadata.nar_size,
            chunking: chunking.id(),
            chunks,
            references: metadata.references.clone(),
            deriver: metadata.deriver.clone(),
            ca: metadata.ca.clone(),
            sigs: metadata.signatures.clone(),
            provenance,
            serving_node_id,
            signature: None,
            created_at,
        }
    }

    /// Validates structure, bounds, chunk map and metadata without performing
    /// canonical serialization/signature verification. Canonical byte bounds
    /// are checked incrementally before any full serialization.
    pub fn validate_fields(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        validate_nix_store_path(&self.store_path)?;
        if self.version != STORE_PATH_MANIFEST_VERSION {
            return Err(StorePathError::Invalid(format!(
                "unsupported store-path manifest version {}",
                self.version
            )));
        }
        if self.nar_size == 0 {
            return Err(StorePathError::Invalid(
                "manifest nar_size must be greater than zero".into(),
            ));
        }
        if limits.max_nar_bytes > 0 && self.nar_size > limits.max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "manifest nar_size {} exceeds configured max_nar_bytes {}",
                self.nar_size, limits.max_nar_bytes
            )));
        }
        let spec = ChunkingSpec::parse(&self.chunking)?;
        if self.chunks.len() > limits.effective_max_chunks() {
            return Err(StorePathError::Limit(format!(
                "manifest has {} chunks, maximum is {}",
                self.chunks.len(),
                limits.effective_max_chunks()
            )));
        }
        if self.chunks.is_empty() {
            return Err(StorePathError::Invalid(
                "manifest must contain at least one chunk".into(),
            ));
        }
        let mut offset = 0u64;
        for chunk in &self.chunks {
            if chunk.offset != offset {
                return Err(StorePathError::Invalid(
                    "manifest chunks must be contiguous and ordered".into(),
                ));
            }
            chunk.validate(&spec, limits)?;
            offset = offset
                .checked_add(chunk.raw_len)
                .ok_or_else(|| StorePathError::Limit("chunk size overflow".into()))?;
        }
        if offset != self.nar_size {
            return Err(StorePathError::Invalid(
                "manifest chunk lengths must sum to nar_size".into(),
            ));
        }
        if self.references.len() > limits.max_references_per_path {
            return Err(StorePathError::Limit(format!(
                "manifest references exceed {} per-path limit",
                limits.max_references_per_path
            )));
        }
        validate_reference_list(&self.references)?;
        if let Some(deriver) = &self.deriver {
            validate_nix_store_path(deriver)?;
        }
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
            crate::store_path::ca::verify_manifest_ca_static(self)?;
        }
        validate_sig_list(&self.sigs)?;
        self.provenance.validate()?;
        validate_manifest_chunk_budget(self, limits)?;
        Ok(())
    }

    /// Validates structure, bounds, chunk map, references and signature.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        self.validate_fields(limits)?;
        let encoded_len = self.canonical_bytes()?.len();
        if encoded_len > limits.max_manifest_bytes {
            return Err(StorePathError::Limit(format!(
                "manifest size {encoded_len} exceeds {} bytes",
                limits.max_manifest_bytes
            )));
        }
        if let Some(_signature) = &self.signature {
            self.verify_signature()?;
        }
        Ok(())
    }

    /// Canonical signing bytes: the manifest without `signature`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, StorePathError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| StorePathError::Invalid(error.to_string()))
    }

    /// Canonical complete manifest bytes (including signature, when present).
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, StorePathError> {
        canonical_json(self).map_err(|error| StorePathError::Invalid(error.to_string()))
    }

    /// Parses a strict canonical manifest document.
    pub fn parse_canonical(bytes: &[u8], max_bytes: usize) -> Result<Self, StorePathError> {
        decode_canonical(
            bytes,
            &JsonLimits {
                max_bytes,
                ..JsonLimits::default()
            },
        )
        .map_err(|error| StorePathError::Invalid(error.to_string()))
    }

    /// BLAKE3-256 of the canonical manifest bytes (including signature).
    pub fn manifest_hash(&self) -> Result<ArtifactHash, StorePathError> {
        Ok(ArtifactHash::of_bytes(&self.canonical_bytes()?))
    }

    /// Signs the manifest with the serving node key.
    pub fn sign(&mut self, key: &NodeKeypair) -> Result<(), StorePathError> {
        self.serving_node_id = key.node_id();
        let bytes = self.signing_bytes()?;
        self.signature = Some(key.sign(&bytes));
        Ok(())
    }

    /// Verifies the node signature against `serving_node_id`.
    pub fn verify_signature(&self) -> Result<(), StorePathError> {
        let signature = self.signature.as_ref().ok_or_else(|| {
            StorePathError::TrustSignature("manifest signature is missing".into())
        })?;
        let bytes = self.signing_bytes()?;
        if !self.serving_node_id.verify(&bytes, signature) {
            return Err(StorePathError::TrustSignature(
                "manifest signature does not verify".into(),
            ));
        }
        Ok(())
    }

    /// Nix fingerprint signed by Nix keys for this path.
    pub fn fingerprint(&self) -> Result<String, StorePathError> {
        store_path_fingerprint(
            &self.store_path,
            self.nar_hash,
            self.nar_size,
            &self.references,
        )
    }

    /// Whether this path is content-addressed.
    pub fn is_content_addressed(&self) -> bool {
        self.ca.is_some()
    }

    /// Canonical SHA-256 digest of this manifest's NAR (helper for stub
    /// implementations that need a deterministic manifest identity).
    pub fn canonical_sha256(&self) -> Result<[u8; 32], StorePathError> {
        let digest = Sha256::digest(self.canonical_bytes()?);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Ok(bytes)
    }
}

/// Header of a streamed manifest (all fields except chunks and signature).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathManifestHeader {
    /// Request id echoed in response.
    pub request_id: String,
    /// Authorization scope (core or cache namespace).
    pub scope: StorePathScope,
    /// Manifest format version.
    pub version: u32,
    /// Full store path this NAR belongs to.
    pub store_path: String,
    /// SHA-256 of the raw uncompressed NAR.
    pub nar_hash: NixSha256,
    /// Size of the raw uncompressed NAR.
    pub nar_size: u64,
    /// Versioned chunking identifier.
    pub chunking: String,
    /// Sorted unique references.
    #[serde(default)]
    pub references: Vec<String>,
    /// Deriver store path, when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// Optional CA field.
    #[serde(default)]
    pub ca: Option<String>,
    /// Nix signatures.
    #[serde(default)]
    pub sigs: Vec<String>,
    /// Provenance metadata.
    #[serde(default)]
    pub provenance: StorePathProvenance,
    /// Serving node identity.
    pub serving_node_id: NodeId,
    /// Manifest creation time.
    pub created_at: Timestamp,
    /// Canonical manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Ed25519 signature over canonical manifest bytes without signature.
    pub signature: Option<Signature>,
    /// Total number of chunk descriptors.
    pub chunk_count: u64,
    /// Optional cache serving tier (`store-path-v1` cache scope only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<CacheTier>,
}

impl StorePathManifestHeader {
    /// Validates header fields and bounds.
    pub fn validate(&self, limits: &StorePathLimits) -> Result<(), StorePathError> {
        crate::store_path::manifest::validate_label("request_id", &self.request_id)?;
        self.scope.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if self.version != STORE_PATH_MANIFEST_VERSION {
            return Err(StorePathError::Invalid(format!(
                "unsupported manifest version {}",
                self.version
            )));
        }
        if self.nar_size == 0 {
            return Err(StorePathError::Invalid(
                "manifest header nar_size must be greater than zero".into(),
            ));
        }
        if limits.max_nar_bytes > 0 && self.nar_size > limits.max_nar_bytes {
            return Err(StorePathError::Limit(format!(
                "manifest header nar_size {} exceeds max_nar_bytes {}",
                self.nar_size, limits.max_nar_bytes
            )));
        }
        ChunkingSpec::parse(&self.chunking)?;
        if self.references.len() > limits.max_references_per_path {
            return Err(StorePathError::Limit(
                "manifest header references exceed per-path limit".into(),
            ));
        }
        validate_reference_list(&self.references)?;
        if let Some(deriver) = &self.deriver {
            validate_nix_store_path(deriver)?;
        }
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
            crate::store_path::ca::verify_store_path_ca_static(
                &self.store_path,
                &self.references,
                ca,
                self.nar_hash,
            )?;
        }
        validate_sig_list(&self.sigs)?;
        self.provenance.validate()?;
        if self.chunk_count == 0 {
            return Err(StorePathError::Invalid(
                "manifest header chunk_count must be greater than zero".into(),
            ));
        }
        if self.chunk_count > limits.effective_max_chunks() as u64 {
            return Err(StorePathError::Limit(format!(
                "manifest header chunk_count {} exceeds {}",
                self.chunk_count,
                limits.effective_max_chunks()
            )));
        }
        let count = usize::try_from(self.chunk_count).map_err(|_| {
            StorePathError::Limit("manifest header chunk_count exceeds addressable size".into())
        })?;
        let min_descriptor_bytes = count
            .checked_mul(MIN_CANONICAL_NAR_CHUNK_BYTES)
            .and_then(|bytes| bytes.checked_add(count.saturating_sub(1)))
            .ok_or_else(|| StorePathError::Limit("manifest chunk byte budget overflow".into()))?;
        if min_descriptor_bytes > limits.max_manifest_bytes {
            return Err(StorePathError::Limit(format!(
                "manifest header chunk_count {} cannot fit in max_manifest_bytes {}",
                self.chunk_count, limits.max_manifest_bytes
            )));
        }
        match (&self.scope, self.tier) {
            (StorePathScope::Core, Some(_)) => {
                return Err(StorePathError::Invalid(
                    "core manifest header must not carry a cache tier".into(),
                ))
            }
            (StorePathScope::Cache { .. }, Some(tier)) if !tier.is_peer_servable() => {
                return Err(StorePathError::Invalid(
                    "cache manifest header tier must be a peer-servable tier".into(),
                ))
            }
            _ => {}
        }
        Ok(())
    }

    /// Reconstructs a manifest from the header and its ordered chunks.
    pub fn reconstruct(
        &self,
        chunks: Vec<NarChunk>,
        limits: &StorePathLimits,
    ) -> Result<StorePathManifest, StorePathError> {
        self.validate(limits)?;
        if chunks.len() != self.chunk_count as usize {
            return Err(StorePathError::ManifestMismatch(format!(
                "manifest reconstruction has {} chunks but header declares {}",
                chunks.len(),
                self.chunk_count
            )));
        }
        let manifest = StorePathManifest {
            version: self.version,
            store_path: self.store_path.clone(),
            nar_hash: self.nar_hash,
            nar_size: self.nar_size,
            chunking: self.chunking.clone(),
            chunks,
            references: self.references.clone(),
            deriver: self.deriver.clone(),
            ca: self.ca.clone(),
            sigs: self.sigs.clone(),
            provenance: self.provenance.clone(),
            serving_node_id: self.serving_node_id,
            signature: self.signature,
            created_at: self.created_at,
        };
        // Validate bounds and structural fields before canonical
        // serialization/hash so an untrusted chunk list cannot trigger a
        // large allocation before limits are checked.
        manifest.validate_fields(limits)?;
        // Check the canonical hash before signature verification so a
        // mismatched/wrong chunk list is reported as a manifest mismatch.
        if manifest.manifest_hash()? != self.manifest_hash {
            return Err(StorePathError::ManifestMismatch(
                "reconstructed manifest hash does not match header".into(),
            ));
        }
        manifest.validate(limits)?;
        Ok(manifest)
    }
}

/// Incrementally validates manifest descriptor pages with configured count
/// and canonical-byte budgets. It never preallocates from the untrusted
/// header's declared chunk count.
#[derive(Debug)]
pub struct ManifestChunkCollector {
    header: StorePathManifestHeader,
    limits: StorePathLimits,
    chunks: Vec<NarChunk>,
    total_bytes: usize,
    expected_page_index: u64,
    expected_offset: u64,
    complete: bool,
}

impl ManifestChunkCollector {
    /// Starts collecting descriptor pages for `header`.
    pub fn new(
        header: StorePathManifestHeader,
        limits: &StorePathLimits,
    ) -> Result<Self, StorePathError> {
        header.validate(limits)?;
        let base_bytes = canonical_manifest_base_bytes(
            header.version,
            &header.store_path,
            header.nar_hash,
            header.nar_size,
            &header.chunking,
            &header.references,
            &header.deriver,
            &header.ca,
            &header.sigs,
            &header.provenance,
            header.serving_node_id,
            &header.signature,
            header.created_at,
        )?;
        let mut total_bytes = base_bytes;
        let count = usize::try_from(header.chunk_count).map_err(|_| {
            StorePathError::Limit("manifest chunk_count exceeds addressable size".into())
        })?;
        let min_extra = count
            .checked_mul(MIN_CANONICAL_NAR_CHUNK_BYTES)
            .and_then(|bytes| bytes.checked_add(count.saturating_sub(1)))
            .ok_or_else(|| StorePathError::Limit("manifest byte budget overflow".into()))?;
        add_chunk_bytes(
            &mut total_bytes,
            min_extra,
            false,
            limits.max_manifest_bytes,
        )?;
        if total_bytes > limits.max_manifest_bytes {
            return Err(StorePathError::Limit(format!(
                "manifest canonical size would exceed {} bytes",
                limits.max_manifest_bytes
            )));
        }
        Ok(Self {
            header,
            limits: limits.clone(),
            chunks: Vec::new(),
            total_bytes: base_bytes,
            expected_page_index: 0,
            expected_offset: 0,
            complete: false,
        })
    }

    /// Validates and appends one descriptor page.
    pub fn push_page(&mut self, page: &StorePathManifestChunkPage) -> Result<(), StorePathError> {
        if self.complete {
            return Err(StorePathError::Invalid(
                "manifest descriptor page received after final page".into(),
            ));
        }
        page.validate(&self.limits, &self.header)?;
        if page.page_index != self.expected_page_index {
            return Err(StorePathError::ManifestMismatch(format!(
                "manifest chunk page index {} does not match expected {}",
                page.page_index, self.expected_page_index
            )));
        }
        for chunk in &page.chunks {
            if chunk.offset != self.expected_offset {
                return Err(StorePathError::ManifestMismatch(
                    "manifest chunk offsets are not contiguous".into(),
                ));
            }
            self.expected_offset = self
                .expected_offset
                .checked_add(chunk.raw_len)
                .ok_or_else(|| StorePathError::Limit("manifest chunk offset overflow".into()))?;
            if self.chunks.len() >= self.limits.effective_max_chunks() {
                return Err(StorePathError::Limit(format!(
                    "manifest chunk count exceeds {}",
                    self.limits.effective_max_chunks()
                )));
            }
            if self.chunks.len() >= self.header.chunk_count as usize {
                return Err(StorePathError::ManifestMismatch(
                    "manifest descriptor pages contain more chunks than header chunk_count".into(),
                ));
            }
            let chunk_bytes = chunk_canonical_bytes(chunk)?;
            add_chunk_bytes(
                &mut self.total_bytes,
                chunk_bytes,
                !self.chunks.is_empty(),
                self.limits.max_manifest_bytes,
            )?;
            self.chunks.push(chunk.clone());
        }
        self.expected_page_index = self.expected_page_index.saturating_add(1);
        if page.complete {
            self.complete = true;
        }
        Ok(())
    }

    /// Finishes collection, validates completeness and reconstructs the
    /// canonical manifest within all configured bounds.
    pub fn finish(self) -> Result<StorePathManifest, StorePathError> {
        if !self.complete {
            return Err(StorePathError::Protocol(
                "manifest descriptor stream ended before complete page".into(),
            ));
        }
        if self.chunks.len() != self.header.chunk_count as usize {
            return Err(StorePathError::ManifestMismatch(format!(
                "manifest provided {} chunks but header declared {}",
                self.chunks.len(),
                self.header.chunk_count
            )));
        }
        self.header.reconstruct(self.chunks, &self.limits)
    }
}

/// One page of streamed manifest chunk descriptors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathManifestChunkPage {
    /// Request id echoed from the header.
    pub request_id: String,
    /// Authorization scope echoed from the header.
    pub scope: StorePathScope,
    /// Store path of the streamed manifest.
    pub store_path: String,
    /// Canonical manifest hash from the header.
    pub manifest_hash: ArtifactHash,
    /// Monotonic zero-based page index.
    pub page_index: u64,
    /// Chunk descriptors in this page (contiguous, ordered).
    pub chunks: Vec<NarChunk>,
    /// Whether this is the final descriptor page.
    pub complete: bool,
}

impl StorePathManifestChunkPage {
    /// Validates page fields and per-page chunk bounds.
    pub fn validate(
        &self,
        limits: &StorePathLimits,
        header: &StorePathManifestHeader,
    ) -> Result<(), StorePathError> {
        validate_label("request_id", &self.request_id)?;
        self.scope.validate()?;
        validate_nix_store_path(&self.store_path)?;
        if self.request_id != header.request_id
            || self.scope != header.scope
            || self.store_path != header.store_path
            || self.manifest_hash != header.manifest_hash
        {
            return Err(StorePathError::ManifestMismatch(
                "manifest chunk page does not match manifest header".into(),
            ));
        }
        let spec = ChunkingSpec::parse(&header.chunking)?;
        if self.chunks.len() > limits.max_closure_page_entries {
            return Err(StorePathError::Limit(format!(
                "manifest chunk page has {} chunks, maximum is {}",
                self.chunks.len(),
                limits.max_closure_page_entries
            )));
        }
        if self.chunks.is_empty() && !self.complete {
            return Err(StorePathError::Invalid(
                "non-final manifest chunk page must not be empty".into(),
            ));
        }
        for chunk in &self.chunks {
            chunk.validate(&spec, limits)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn metadata(path: &str) -> StorePathMetadata {
        StorePathMetadata {
            store_path: path.into(),
            nar_hash: NixSha256::of_bytes(b"nar"),
            nar_size: 10,
            references: Vec::new(),
            deriver: None,
            ca: None,
            signatures: Vec::new(),
        }
    }

    fn manifest() -> StorePathManifest {
        let chunks = vec![
            NarChunk {
                content_hash: ArtifactHash::of_bytes(b"hello"),
                offset: 0,
                raw_len: 4,
            },
            NarChunk {
                content_hash: ArtifactHash::of_bytes(b"world"),
                offset: 4,
                raw_len: 6,
            },
        ];
        StorePathManifest::from_metadata(
            &metadata("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root"),
            ChunkingSpec {
                min: 64,
                avg: 128,
                max: 512,
            },
            chunks,
            StorePathProvenance::default(),
            key(7).node_id(),
            from_unix_secs(1_700_000_000),
        )
    }

    #[test]
    fn manifest_validates_chunk_bounds_and_contiguity() {
        let m = manifest();
        m.validate(&StorePathLimits::default()).unwrap();
        let mut bad = m.clone();
        bad.chunks[1].offset = 5;
        assert!(bad.validate(&StorePathLimits::default()).is_err());
        let mut bad = m.clone();
        bad.chunks[0].raw_len = 5;
        assert!(bad.validate(&StorePathLimits::default()).is_err());
        let mut bad = m.clone();
        bad.nar_size = 11;
        assert!(bad.validate(&StorePathLimits::default()).is_err());
        let mut bad = m.clone();
        bad.chunks.clear();
        assert!(bad.validate(&StorePathLimits::default()).is_err());
        let mut bad = m.clone();
        bad.chunks[0].raw_len = 1024 * 1024 + 1;
        bad.chunks[1].offset = bad.chunks[0].raw_len;
        bad.nar_size = bad.chunks[0].raw_len + 6;
        assert!(bad.validate(&StorePathLimits::default()).is_err());
    }

    #[test]
    fn manifest_signing_hash_and_canonical_roundtrip() {
        let mut m = manifest();
        m.sign(&key(7)).unwrap();
        m.validate(&StorePathLimits::default()).unwrap();
        m.verify_signature().unwrap();
        let bytes = m.canonical_bytes().unwrap();
        let parsed = StorePathManifest::parse_canonical(
            &bytes,
            StorePathLimits::default().max_manifest_bytes,
        )
        .unwrap();
        assert_eq!(parsed, m);
        parsed.verify_signature().unwrap();
        let hash = m.manifest_hash().unwrap();
        assert_eq!(hash, parsed.manifest_hash().unwrap());

        let mut tampered = m.clone();
        tampered.store_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-other".into();
        assert!(matches!(
            tampered.verify_signature(),
            Err(StorePathError::TrustSignature(_))
        ));
        let mut missing = manifest();
        assert!(matches!(
            missing.verify_signature(),
            Err(StorePathError::TrustSignature(_))
        ));
        missing.serving_node_id = key(9).node_id();
        missing.sign(&key(9)).unwrap();
        assert_eq!(missing.serving_node_id, key(9).node_id());
    }

    #[test]
    fn manifest_rejects_secret_metadata_bad_paths_and_duplicate_sigs() {
        let mut m = manifest();
        m.provenance
            .metadata
            .insert("api_token".into(), "secret".into());
        assert!(m.validate(&StorePathLimits::default()).is_err());

        let mut m = manifest();
        m.store_path = "/nix/store/../escape".into();
        assert!(matches!(
            m.validate(&StorePathLimits::default()),
            Err(StorePathError::Path(_))
        ));

        let mut m = manifest();
        let sig = format!(
            "test-1:{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [1u8; 64])
        );
        m.sigs = vec![sig.clone(), sig];
        assert!(m.validate(&StorePathLimits::default()).is_err());
    }

    #[test]
    fn manifest_header_reconstructs_and_detects_mismatch() {
        let mut m = manifest();
        m.sign(&key(7)).unwrap();
        let header = StorePathManifestHeader {
            request_id: "req-1".into(),
            scope: StorePathScope::Core,
            version: m.version,
            store_path: m.store_path.clone(),
            nar_hash: m.nar_hash,
            nar_size: m.nar_size,
            chunking: m.chunking.clone(),
            references: m.references.clone(),
            deriver: m.deriver.clone(),
            ca: m.ca.clone(),
            sigs: m.sigs.clone(),
            provenance: m.provenance.clone(),
            serving_node_id: m.serving_node_id,
            created_at: m.created_at,
            manifest_hash: m.manifest_hash().unwrap(),
            signature: m.signature,
            chunk_count: m.chunks.len() as u64,
            tier: None,
        };
        header.validate(&StorePathLimits::default()).unwrap();
        let reconstructed = header
            .reconstruct(m.chunks.clone(), &StorePathLimits::default())
            .unwrap();
        assert_eq!(reconstructed, m);
        let mut bad = m.chunks.clone();
        bad[0].content_hash = ArtifactHash::of_bytes(b"bad");
        assert!(matches!(
            header.reconstruct(bad, &StorePathLimits::default()),
            Err(StorePathError::ManifestMismatch(_))
        ));
    }

    #[test]
    fn metadata_validation_matches_path_rules() {
        let valid = metadata("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root");
        valid.validate().unwrap();
        let mut bad = valid.clone();
        bad.references = vec![
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-b".into(),
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a".into(),
        ];
        assert!(bad.validate().is_err());
        let mut bad = valid.clone();
        bad.nar_size = 0;
        assert!(bad.validate().is_err());
        let mut bad = valid;
        bad.ca = Some("bad".into());
        assert!(bad.validate().is_err());
    }

    fn budget_header(chunk_count: u64) -> StorePathManifestHeader {
        StorePathManifestHeader {
            request_id: "req-budget".into(),
            scope: StorePathScope::Core,
            version: STORE_PATH_MANIFEST_VERSION,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            nar_hash: NixSha256::of_bytes(b"nar"),
            nar_size: 200_000,
            chunking: "fastcdc-v1:64/128/1048576".into(),
            references: Vec::new(),
            deriver: None,
            ca: None,
            sigs: Vec::new(),
            provenance: StorePathProvenance::default(),
            serving_node_id: key(7).node_id(),
            created_at: from_unix_secs(1_700_000_000),
            manifest_hash: ArtifactHash::of_bytes(b"placeholder"),
            signature: None,
            chunk_count,
            tier: None,
        }
    }

    #[test]
    fn manifest_collector_rejects_huge_headers_and_incremental_budget_overruns() {
        let defaults = StorePathLimits::default();
        let huge = budget_header(16_000_000);
        assert!(matches!(
            huge.validate(&defaults),
            Err(StorePathError::Limit(_))
        ));
        assert!(matches!(
            ManifestChunkCollector::new(huge.clone(), &defaults),
            Err(StorePathError::Limit(_))
        ));
        // A low configured manifest bound rejects before any descriptor page
        // arrives, even when max_chunks is huge.
        let low = StorePathLimits {
            max_chunks: 1_000_000,
            max_manifest_bytes: 1024,
            ..Default::default()
        };
        assert!(matches!(
            ManifestChunkCollector::new(huge, &low),
            Err(StorePathError::Limit(_))
        ));

        // Build an exact budget that only fits the minimum descriptor size;
        // real descriptors with larger offsets/lengths exceed it while pages
        // arrive, before finish/hash/serialization.
        let header = budget_header(2);
        let skeleton = StorePathManifest {
            version: header.version,
            store_path: header.store_path.clone(),
            nar_hash: header.nar_hash,
            nar_size: header.nar_size,
            chunking: header.chunking.clone(),
            chunks: Vec::new(),
            references: header.references.clone(),
            deriver: header.deriver.clone(),
            ca: header.ca.clone(),
            sigs: header.sigs.clone(),
            provenance: header.provenance.clone(),
            serving_node_id: header.serving_node_id,
            signature: header.signature,
            created_at: header.created_at,
        };
        let base_bytes = skeleton.canonical_bytes().unwrap().len();
        let min_extra = 2 * MIN_CANONICAL_NAR_CHUNK_BYTES + 1;
        let limits = StorePathLimits {
            max_manifest_bytes: base_bytes + min_extra,
            ..Default::default()
        };
        let mut collector = ManifestChunkCollector::new(header.clone(), &limits).unwrap();
        let page = StorePathManifestChunkPage {
            request_id: header.request_id.clone(),
            scope: header.scope.clone(),
            store_path: header.store_path.clone(),
            manifest_hash: header.manifest_hash,
            page_index: 0,
            chunks: vec![
                NarChunk {
                    content_hash: ArtifactHash::of_bytes(b"a"),
                    offset: 0,
                    raw_len: 100_000,
                },
                NarChunk {
                    content_hash: ArtifactHash::of_bytes(b"b"),
                    offset: 100_000,
                    raw_len: 100_000,
                },
            ],
            complete: true,
        };
        assert_eq!(
            collector.push_page(&page).unwrap_err().code(),
            "store.limit"
        );

        // Wrong page index, gap offset, and incomplete stream fail closed.
        let mut collector = ManifestChunkCollector::new(header.clone(), &defaults).unwrap();
        let mut bad_page = page.clone();
        bad_page.page_index = 1;
        assert_eq!(
            collector.push_page(&bad_page).unwrap_err().code(),
            "store.manifest.mismatch"
        );
        let mut gap_page = page.clone();
        gap_page.chunks[1].offset = 100_001;
        assert_eq!(
            collector.push_page(&gap_page).unwrap_err().code(),
            "store.manifest.mismatch"
        );
        let truncated = ManifestChunkCollector::new(header.clone(), &defaults).unwrap();
        assert_eq!(truncated.finish().unwrap_err().code(), "store.protocol");
        let mut valid_header = header;
        let mut manifest_for_hash = skeleton.clone();
        manifest_for_hash.chunks = page.chunks.clone();
        valid_header.manifest_hash = manifest_for_hash.manifest_hash().unwrap();
        let mut valid_page = page.clone();
        valid_page.manifest_hash = valid_header.manifest_hash;
        let mut valid = ManifestChunkCollector::new(valid_header, &defaults).unwrap();
        valid.push_page(&valid_page).unwrap();
        let manifest = valid.finish().unwrap();
        assert_eq!(manifest.chunks.len(), 2);
    }
}
