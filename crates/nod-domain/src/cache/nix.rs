//! Nix binary-cache protocol primitives: hashes, signatures, keys, narinfo
//! and `nix-cache-info`.
//!
//! All parsing and validation is pure and deterministic. Secret key material
//! lives only in [`NixSigningKey`], whose `Debug` implementation is redacted
//! and whose memory is overwritten on drop; it never implements `Serialize`
//! or `JsonSchema`.

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use ed25519_dalek::{Signature as DalekSignature, Signer, SigningKey, Verifier, VerifyingKey};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::artifact::{
    decode_nix_sha256, nix_base32_encode, parse_nix_signature, validate_nix_store_path,
    ArtifactError, ArtifactHash,
};
use crate::cache::model::{CacheCompression, CacheLimits};
use crate::time::{now, Timestamp};

/// Default Nix store directory exposed by the binary cache.
pub const NIX_STORE_DIR: &str = "/nix/store";
/// Maximum accepted narinfo document size.
pub const MAX_NARINFO_BYTES: usize = 1024 * 1024;
/// Default `Priority` emitted by `nix-cache-info`.
pub const DEFAULT_CACHE_PRIORITY: i32 = 30;

const NIX_BASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// Nix sha256 hash with canonical `sha256:<nix-base32>` text form (the form
/// used by narinfo and signatures). SRI `sha256-<base64>` conversion helpers
/// are provided for bridging `nix path-info` metadata.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NixSha256([u8; 32]);

impl NixSha256 {
    /// Wraps raw digest bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Hashes data with SHA-256.
    pub fn of_bytes(data: &[u8]) -> Self {
        let digest = Sha256::digest(data);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Self(bytes)
    }

    /// Raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parses canonical narinfo form `sha256:<52-char nix-base32>`.
    pub fn parse_narinfo(value: &str) -> Result<Self, ArtifactError> {
        let encoded = value.strip_prefix("sha256:").ok_or_else(|| {
            ArtifactError::InvalidInput(format!("`{value}` must start with `sha256:`"))
        })?;
        Ok(Self(nix_base32_decode(encoded)?))
    }

    /// Parses SRI/`nix path-info` form `sha256-<base64>`.
    pub fn parse_sri(value: &str) -> Result<Self, ArtifactError> {
        decode_nix_sha256(value).map(Self)
    }

    /// Canonical narinfo form `sha256:<nix-base32>`.
    pub fn to_narinfo(&self) -> String {
        format!("sha256:{}", nix_base32_encode(&self.0))
    }

    /// SRI/`nix path-info` form `sha256-<base64>`.
    pub fn to_sri(&self) -> String {
        format!(
            "sha256-{}",
            base64::engine::general_purpose::STANDARD.encode(self.0)
        )
    }
}

impl fmt::Debug for NixSha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NixSha256")
            .field(&self.to_narinfo())
            .finish()
    }
}

impl fmt::Display for NixSha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_narinfo())
    }
}

impl Serialize for NixSha256 {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_narinfo())
    }
}

impl<'de> Deserialize<'de> for NixSha256 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        NixSha256::parse_narinfo(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for NixSha256 {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NixSha256".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::NixSha256").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^sha256:[0-9abcdfghijklmnpqrsvwxyz]{52}$",
            "description": "Nix SHA-256 hash in narinfo form `sha256:<nix-base32>`."
        })
    }
}

/// Decodes Nix base32 (reverse-digit order, alphabet `0123456789abcdfghijklmnpqrsvwxyz`).
pub fn nix_base32_decode(encoded: &str) -> Result<[u8; 32], ArtifactError> {
    if encoded.len() != 52 {
        return Err(ArtifactError::InvalidInput(format!(
            "Nix base32 sha256 hash must be 52 characters, got {}",
            encoded.len()
        )));
    }
    let bytes = encoded.as_bytes();
    let mut out = [0u8; 32];
    for (char_index, byte) in bytes.iter().enumerate() {
        let value = NIX_BASE32_ALPHABET
            .iter()
            .position(|candidate| candidate == byte)
            .ok_or_else(|| {
                ArtifactError::InvalidInput(format!(
                    "invalid Nix base32 character `{}`",
                    *byte as char
                ))
            })? as u16;
        // Encoder emits digits reversed: encoded[51 - n] is digit n.
        let n = bytes.len() - 1 - char_index;
        if n == 51 && (value & !1) != 0 {
            return Err(ArtifactError::InvalidInput(
                "non-zero unused bits in Nix base32 hash".into(),
            ));
        }
        let bit = n * 5;
        let index = bit / 8;
        let shift = bit % 8;
        if index < out.len() {
            out[index] |= ((value << shift) & 0xff) as u8;
        }
        if shift > 3 && index + 1 < out.len() {
            out[index + 1] |= (value >> (8 - shift)) as u8;
        }
    }
    Ok(out)
}

/// One Nix binary cache signing key (secret key, 0600 file).
///
/// The key parses Nix's `nix key generate-secret` format
/// `<name>:<base64(seed || public-key)>` and signs with Ed25519 in the same
/// deterministic manner as libsodium/Nix. Secret bytes are never formatted in
/// `Debug` and are zeroized on drop.
pub struct NixSigningKey {
    name: String,
    secret: [u8; 64],
    public: [u8; 32],
}

impl fmt::Debug for NixSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NixSigningKey")
            .field("name", &self.name)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl Drop for NixSigningKey {
    fn drop(&mut self) {
        for byte in &mut self.secret {
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl NixSigningKey {
    /// Parses a Nix secret key string (`<name>:<base64>`).
    pub fn parse(raw: &str) -> Result<Self, ArtifactError> {
        let raw = raw.trim();
        let (name, encoded) = raw.split_once(':').ok_or_else(|| {
            ArtifactError::InvalidInput("Nix secret key must be `<name>:<base64>`".into())
        })?;
        validate_key_name(name)?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| {
                ArtifactError::InvalidInput("Nix secret key is not valid base64".into())
            })?;
        if decoded.len() != 64 {
            return Err(ArtifactError::InvalidInput(format!(
                "Nix secret key must decode to 64 bytes, got {}",
                decoded.len()
            )));
        }
        let mut secret = [0u8; 64];
        secret.copy_from_slice(&decoded);
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&secret[..32]);
        let signing = SigningKey::from_bytes(&seed);
        let derived = signing.verifying_key().to_bytes();
        if derived != secret[32..] {
            return Err(ArtifactError::InvalidInput(
                "Nix secret key public half does not match its seed".into(),
            ));
        }
        Ok(Self {
            name: name.to_string(),
            secret,
            public: derived,
        })
    }

    /// Parses a Nix public key (`<name>:<base64(32 bytes)>`).
    pub fn parse_public_key(raw: &str) -> Result<(String, VerifyingKey), ArtifactError> {
        let (name, encoded) = raw.trim().split_once(':').ok_or_else(|| {
            ArtifactError::InvalidInput("Nix public key must be `<name>:<base64>`".into())
        })?;
        validate_key_name(name)?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| {
                ArtifactError::InvalidInput("Nix public key is not valid base64".into())
            })?;
        let bytes: [u8; 32] = decoded
            .try_into()
            .map_err(|_| ArtifactError::InvalidInput("Nix public key must be 32 bytes".into()))?;
        let key = VerifyingKey::from_bytes(&bytes).map_err(|_| {
            ArtifactError::InvalidInput("Nix public key is not a valid Ed25519 point".into())
        })?;
        Ok((name.to_string(), key))
    }

    /// Key name as emitted in `Sig:` lines.
    pub fn key_name(&self) -> &str {
        &self.name
    }

    /// Public key in Nix `<name>:<base64>` form.
    pub fn public_key(&self) -> String {
        format!(
            "{}:{}",
            self.name,
            base64::engine::general_purpose::STANDARD.encode(self.public)
        )
    }

    /// Signs a Nix store-path fingerprint and returns a `Sig:` value.
    pub fn sign_fingerprint(&self, fingerprint: &str) -> String {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&self.secret[..32]);
        let signing = SigningKey::from_bytes(&seed);
        let signature = signing.sign(fingerprint.as_bytes());
        format!(
            "{}:{}",
            self.name,
            base64::engine::general_purpose::STANDARD.encode(signature.to_bytes())
        )
    }

    /// Signs a raw byte message and returns the 64-byte signature.
    pub fn sign_bytes(&self, message: &[u8]) -> [u8; 64] {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&self.secret[..32]);
        let signing = SigningKey::from_bytes(&seed);
        signing.sign(message).to_bytes()
    }
}

fn validate_key_name(name: &str) -> Result<(), ArtifactError> {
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

/// Verifies one Nix path fingerprint signature against a list of trusted
/// public keys (`<name>:<base64>`).
pub fn verify_nix_fingerprint(
    fingerprint: &str,
    signatures: &[String],
    trusted_public_keys: &[String],
) -> Result<bool, ArtifactError> {
    if trusted_public_keys.is_empty() {
        return Ok(false);
    }
    let parsed_keys = trusted_public_keys
        .iter()
        .map(|key| NixSigningKey::parse_public_key(key))
        .collect::<Result<Vec<_>, _>>()?;
    let mut parsed_signatures = Vec::with_capacity(signatures.len());
    for signature in signatures {
        parsed_signatures.push(parse_nix_signature(signature)?);
    }
    for (sig_name, sig_bytes) in &parsed_signatures {
        let signature = DalekSignature::from_bytes(sig_bytes);
        for (key_name, key) in &parsed_keys {
            if key_name != sig_name {
                continue;
            }
            if key.verify(fingerprint.as_bytes(), &signature).is_ok() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Builds the Nix store-path fingerprint signed by cache keys.
pub fn store_path_fingerprint(
    store_path: &str,
    nar_hash: NixSha256,
    nar_size: u64,
    references: &[String],
) -> Result<String, ArtifactError> {
    validate_nix_store_path(store_path)?;
    let mut refs: Vec<&str> = references.iter().map(String::as_str).collect();
    refs.sort_unstable();
    refs.dedup();
    for reference in &refs {
        validate_nix_store_path(reference)?;
    }
    Ok(format!(
        "1;{};{};{};{}",
        store_path,
        nar_hash.to_narinfo(),
        nar_size,
        refs.join(",")
    ))
}

/// `nix-cache-info` document served at `/nix-cache-info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NixCacheInfo {
    /// `StoreDir:` value (always `/nix/store`).
    #[serde(default = "default_store_dir")]
    pub store_dir: String,
    /// `WantMassQuery:` value (`1` for ordinary binary caches).
    #[serde(default = "default_want_mass_query")]
    pub want_mass_query: bool,
    /// `Priority:` value.
    #[serde(default = "default_priority")]
    pub priority: i32,
}

fn default_store_dir() -> String {
    NIX_STORE_DIR.to_string()
}

fn default_want_mass_query() -> bool {
    true
}

fn default_priority() -> i32 {
    DEFAULT_CACHE_PRIORITY
}

impl Default for NixCacheInfo {
    fn default() -> Self {
        Self {
            store_dir: default_store_dir(),
            want_mass_query: true,
            priority: DEFAULT_CACHE_PRIORITY,
        }
    }
}

impl NixCacheInfo {
    /// Validates fields allowed by the protocol and our configuration.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.store_dir != NIX_STORE_DIR {
            return Err(ArtifactError::InvalidInput(format!(
                "StoreDir must be `{NIX_STORE_DIR}`, got `{}`",
                self.store_dir
            )));
        }
        if !(-32768..=32767).contains(&self.priority) {
            return Err(ArtifactError::InvalidInput(
                "Priority must fit a 16-bit integer".into(),
            ));
        }
        Ok(())
    }

    /// Canonical `nix-cache-info` text.
    pub fn render(&self) -> Result<String, ArtifactError> {
        self.validate()?;
        Ok(format!(
            "StoreDir: {}\nWantMassQuery: {}\nPriority: {}\n",
            self.store_dir,
            if self.want_mass_query { 1 } else { 0 },
            self.priority
        ))
    }

    /// Parses `nix-cache-info` text.
    pub fn parse(raw: &str) -> Result<Self, ArtifactError> {
        let mut info = Self::default();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line.split_once(':').ok_or_else(|| {
                ArtifactError::InvalidInput("nix-cache-info line missing `:`".into())
            })?;
            let value = value.trim();
            match key.trim() {
                "StoreDir" => info.store_dir = value.to_string(),
                "WantMassQuery" => {
                    info.want_mass_query = match value {
                        "0" => false,
                        "1" => true,
                        other => {
                            return Err(ArtifactError::InvalidInput(format!(
                                "invalid WantMassQuery `{other}`"
                            )))
                        }
                    }
                }
                "Priority" => {
                    info.priority = value.parse().map_err(|_| {
                        ArtifactError::InvalidInput(format!("invalid Priority `{value}`"))
                    })?;
                }
                _ => {}
            }
        }
        info.validate()?;
        Ok(info)
    }
}

/// Parsed Nix `.narinfo` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NarInfo {
    /// Full root store path (`/nix/store/<hash>-<name>`).
    pub store_path: String,
    /// Relative URL under the cache (`nar/<file>`).
    pub url: String,
    /// NAR compression. Always emitted explicitly.
    pub compression: CacheCompression,
    /// SHA-256 of the stored (compressed) NAR file.
    pub file_hash: NixSha256,
    /// Size of the stored file in bytes.
    pub file_size: u64,
    /// SHA-256 of the uncompressed NAR.
    pub nar_hash: NixSha256,
    /// Size of the uncompressed NAR in bytes.
    pub nar_size: u64,
    /// Reference store path base names, sorted and unique.
    #[serde(default)]
    pub references: Vec<String>,
    /// Deriver store path base name (`<hash>-<name>.drv`, without
    /// `/nix/store/`), when known.
    #[serde(default)]
    pub deriver: Option<String>,
    /// Nix signatures (`<key-name>:<base64>`), in emitted order.
    #[serde(default)]
    pub sigs: Vec<String>,
    /// Optional content-addressed field (`text:...` / `fixed:...`).
    #[serde(default)]
    pub ca: Option<String>,
}

impl NarInfo {
    /// Validates fields, hashes, sizes, store path, URL and references.
    pub fn validate(&self, limits: &CacheLimits) -> Result<(), ArtifactError> {
        validate_nix_store_path(&self.store_path)?;
        validate_relative_nar_url(&self.url)?;
        if self.file_size == 0 {
            return Err(ArtifactError::InvalidInput(
                "narinfo FileSize must be greater than zero".into(),
            ));
        }
        if self.nar_size == 0 {
            return Err(ArtifactError::InvalidInput(
                "narinfo NarSize must be greater than zero".into(),
            ));
        }
        if self.nar_size > limits.max_nar_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "narinfo NarSize {} exceeds {} bytes",
                self.nar_size, limits.max_nar_bytes
            )));
        }
        let mut previous: Option<&str> = None;
        for reference in &self.references {
            validate_reference_basename(reference)?;
            if let Some(previous) = previous {
                if reference.as_str() <= previous {
                    return Err(ArtifactError::InvalidInput(
                        "narinfo References must be sorted and unique".into(),
                    ));
                }
            }
            previous = Some(reference.as_str());
        }
        if let Some(deriver) = &self.deriver {
            validate_reference_basename(deriver)?;
        }
        for signature in &self.sigs {
            parse_nix_signature(signature)?;
        }
        if let Some(ca) = &self.ca {
            validate_ca_field(ca)?;
        }
        Ok(())
    }

    /// Store path hash part (the 32-character base name prefix).
    pub fn store_path_hash(&self) -> Result<&str, ArtifactError> {
        store_path_hash(&self.store_path)
    }

    /// Full `/nix/store/<hash>-<name>.drv` deriver path, when known.
    pub fn deriver_store_path(&self) -> Result<Option<String>, ArtifactError> {
        match &self.deriver {
            Some(deriver) => {
                validate_reference_basename(deriver)?;
                Ok(Some(format!("{NIX_STORE_DIR}/{deriver}")))
            }
            None => Ok(None),
        }
    }

    /// Nix fingerprint covered by `Sig:` lines.
    pub fn fingerprint(&self) -> Result<String, ArtifactError> {
        let references: Vec<String> = self
            .references
            .iter()
            .map(|reference| format!("{NIX_STORE_DIR}/{reference}"))
            .collect();
        store_path_fingerprint(&self.store_path, self.nar_hash, self.nar_size, &references)
    }

    /// Canonical narinfo text. Unknown fields are never emitted.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("StorePath: {}\n", self.store_path));
        out.push_str(&format!("URL: {}\n", self.url));
        out.push_str(&format!("Compression: {}\n", self.compression.as_str()));
        out.push_str(&format!("FileHash: {}\n", self.file_hash.to_narinfo()));
        out.push_str(&format!("FileSize: {}\n", self.file_size));
        out.push_str(&format!("NarHash: {}\n", self.nar_hash.to_narinfo()));
        out.push_str(&format!("NarSize: {}\n", self.nar_size));
        out.push_str(&format!("References: {}\n", self.references.join(" ")));
        out.push_str(&format!(
            "Deriver: {}\n",
            self.deriver.as_deref().unwrap_or("unknown-deriver")
        ));
        for signature in &self.sigs {
            out.push_str(&format!("Sig: {signature}\n"));
        }
        if let Some(ca) = &self.ca {
            out.push_str(&format!("CA: {ca}\n"));
        }
        out
    }

    /// Parses narinfo text; unknown fields are ignored (Nix forward
    /// compatibility), duplicate single-valued fields are rejected, duplicate
    /// `Sig:` lines are preserved.
    pub fn parse(raw: &str, limits: &CacheLimits) -> Result<Self, ArtifactError> {
        if raw.len() > limits.max_narinfo_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "narinfo document exceeds {} bytes",
                limits.max_narinfo_bytes
            )));
        }
        let mut fields: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        let mut sigs = Vec::new();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line
                .split_once(':')
                .ok_or_else(|| ArtifactError::InvalidInput("narinfo line missing `:`".into()))?;
            let key = key.trim();
            let value = value.trim();
            match key {
                "Sig" => sigs.push(value.to_string()),
                "StorePath" | "URL" | "Compression" | "FileHash" | "FileSize" | "NarHash"
                | "NarSize" | "References" | "Deriver" | "CA"
                    if fields.insert(key.to_string(), value.to_string()).is_some() =>
                {
                    return Err(ArtifactError::InvalidInput(format!(
                        "duplicate narinfo field `{key}`"
                    )));
                }
                _ => {}
            }
        }
        let required = |name: &str| -> Result<String, ArtifactError> {
            fields.get(name).cloned().ok_or_else(|| {
                ArtifactError::InvalidInput(format!("narinfo is missing required field `{name}`"))
            })
        };
        let store_path = required("StorePath")?;
        let url = required("URL")?;
        let compression = match fields.get("Compression").map(String::as_str) {
            Some("zstd") => CacheCompression::Zstd,
            Some("none") => CacheCompression::None,
            Some("bzip2") => {
                return Err(ArtifactError::InvalidInput(
                    "narinfo Compression `bzip2` is unsupported".into(),
                ))
            }
            Some(other) => {
                return Err(ArtifactError::InvalidInput(format!(
                    "unsupported narinfo Compression `{other}`"
                )))
            }
            None => {
                return Err(ArtifactError::InvalidInput(
                    "narinfo Compression is omitted (Nix default bzip2 is unsupported); always emit Compression explicitly".into(),
                ))
            }
        };
        let file_hash = NixSha256::parse_narinfo(&required("FileHash")?)?;
        let file_size = parse_u64_field("FileSize", &required("FileSize")?)?;
        let nar_hash = NixSha256::parse_narinfo(&required("NarHash")?)?;
        let nar_size = parse_u64_field("NarSize", &required("NarSize")?)?;
        let references_raw = fields.get("References").cloned().unwrap_or_default();
        let mut references: Vec<String> = references_raw
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        references.sort();
        references.dedup();
        let deriver = match fields.get("Deriver").map(String::as_str) {
            None | Some("") | Some("unknown-deriver") => None,
            Some(value) => Some(value.to_string()),
        };
        let ca = fields.get("CA").cloned().filter(|value| !value.is_empty());
        sigs.sort();
        sigs.dedup();
        let info = Self {
            store_path,
            url,
            compression,
            file_hash,
            file_size,
            nar_hash,
            nar_size,
            references,
            deriver,
            sigs,
            ca,
        };
        info.validate(limits)?;
        Ok(info)
    }
}

fn parse_u64_field(name: &str, value: &str) -> Result<u64, ArtifactError> {
    value
        .parse::<u64>()
        .map_err(|_| ArtifactError::InvalidInput(format!("invalid narinfo {name} `{value}`")))
}

/// Returns the 32-character store-path hash part.
pub fn store_path_hash(store_path: &str) -> Result<&str, ArtifactError> {
    validate_nix_store_path(store_path)?;
    let base = store_path
        .strip_prefix("/nix/store/")
        .ok_or_else(|| ArtifactError::InvalidStorePath(store_path.to_string()))?;
    Ok(&base[..32])
}

/// Validates a reference base name (`<32-char hash>-<name>`).
pub fn validate_reference_basename(value: &str) -> Result<(), ArtifactError> {
    if value.contains('/') {
        return Err(ArtifactError::InvalidInput(format!(
            "narinfo reference `{value}` must be a base name without `/`"
        )));
    }
    validate_nix_store_path(&format!("{NIX_STORE_DIR}/{value}"))
}

/// Validates a relative `nar/<file>` URL safe for serving and staging.
pub fn validate_relative_nar_url(url: &str) -> Result<String, ArtifactError> {
    let Some(file) = url.strip_prefix("nar/") else {
        return Err(ArtifactError::InvalidInput(format!(
            "narinfo URL `{url}` must be relative `nar/<file>`"
        )));
    };
    if file.is_empty()
        || file.len() > 128
        || file == "."
        || file == ".."
        || file.contains('/')
        || file.contains('\\')
        || file.contains("..")
        || !file
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(ArtifactError::InvalidInput(format!(
            "unsafe narinfo URL file `{url}`"
        )));
    }
    Ok(file.to_string())
}

/// Validates a CA field value.
pub fn validate_ca_field(value: &str) -> Result<(), ArtifactError> {
    if value.is_empty()
        || value.len() > 256
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ArtifactError::InvalidInput(
            "CA field must be a bounded token without whitespace".into(),
        ));
    }
    if !(value.starts_with("text:") || value.starts_with("fixed:")) {
        return Err(ArtifactError::InvalidInput(format!(
            "CA field `{value}` must start with `text:` or `fixed:`"
        )));
    }
    Ok(())
}

/// Converts a full store path reference into its base name.
pub fn reference_basename(path: &str) -> Result<&str, ArtifactError> {
    validate_nix_store_path(path)?;
    path.strip_prefix("/nix/store/")
        .ok_or_else(|| ArtifactError::InvalidStorePath(path.to_string()))
}

/// Parses a Nix secret key file's text content (permissions must be checked at
/// the I/O boundary before calling this).
pub fn parse_nix_signing_key(raw: &str) -> Result<NixSigningKey, ArtifactError> {
    NixSigningKey::parse(raw)
}

/// Deterministic mapping helper for tests and hashing of non-secret data.
pub fn blake3_content_hash(data: &[u8]) -> ArtifactHash {
    ArtifactHash::of_bytes(data)
}

/// Re-exported timestamp helper for NarInfo timestamps if callers need one.
pub fn current_timestamp() -> Timestamp {
    now()
}

impl FromStr for NixSha256 {
    type Err = ArtifactError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_narinfo(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_base32_roundtrips_and_matches_known_vector() {
        // sha256("abc") = ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
        let bytes: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        let encoded = nix_base32_encode(&bytes);
        assert_eq!(encoded.len(), 52);
        assert_eq!(nix_base32_decode(&encoded).unwrap(), bytes);
        assert_eq!(
            NixSha256::of_bytes(b"abc").to_narinfo(),
            format!("sha256:{encoded}")
        );
        assert_eq!(
            NixSha256::of_bytes(b"abc").to_sri(),
            "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="
        );
        assert!(nix_base32_decode(&encoded[..51]).is_err());
        assert!(nix_base32_decode(&encoded.replace('0', "o")).is_err());
    }

    #[test]
    fn signing_key_parses_signs_and_verifies_like_nix() {
        // Generated with `nix key generate-secret --key-name test`.
        let raw = "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==";
        let key = NixSigningKey::parse(raw).unwrap();
        assert!(key.public_key().starts_with("test:"));
        let fingerprint = "1;/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root;sha256:0000000000000000000000000000000000000000000000000000;1;";
        let signature = key.sign_fingerprint(fingerprint);
        assert!(signature.starts_with("test:"));
        assert!(verify_nix_fingerprint(fingerprint, &[signature], &[key.public_key()]).unwrap());
        assert!(!verify_nix_fingerprint(
            "other",
            &[key.sign_fingerprint(fingerprint)],
            &[key.public_key()]
        )
        .unwrap());
        assert!(NixSigningKey::parse("bad").is_err());
        assert!(NixSigningKey::parse(&raw.replace("test:", "")).is_err());
        assert!(!format!("{key:?}").contains("+YOT"));
    }

    fn sample_narinfo() -> NarInfo {
        NarInfo {
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            url: "nar/abcdef.nar.zst".into(),
            compression: CacheCompression::Zstd,
            file_hash: NixSha256::of_bytes(b"file"),
            file_size: 4,
            nar_hash: NixSha256::of_bytes(b"nar"),
            nar_size: 3,
            references: vec!["0123456789abcdfghijklmnpqrsvwxyz-base".into()],
            deriver: None,
            sigs: vec![format!(
                "test:{}",
                base64::engine::general_purpose::STANDARD.encode([1u8; 64])
            )],
            ca: Some("fixed:r:sha256:0000000000000000000000000000000000000000000000000000".into()),
        }
    }

    #[test]
    fn narinfo_roundtrips_preserves_sigs_and_handles_unknown_fields() {
        let info = sample_narinfo();
        let limits = CacheLimits::default();
        let rendered = info.render();
        assert!(rendered.contains("Compression: zstd\n"));
        assert!(rendered.contains("Deriver: unknown-deriver\n"));
        let padded = format!("{rendered}FutureField: ignored\n");
        let parsed = NarInfo::parse(&padded, &limits).unwrap();
        assert_eq!(
            NarInfo {
                sigs: parsed.sigs.clone(),
                ..info.clone()
            },
            parsed
        );
        assert_eq!(
            info.store_path_hash().unwrap(),
            "0123456789abcdfghijklmnpqrsvwxyz"
        );
        assert!(info
            .fingerprint()
            .unwrap()
            .contains("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base"));
    }

    #[test]
    fn narinfo_rejects_omitted_compression_traversal_duplicates_and_unknown_codec() {
        let limits = CacheLimits::default();
        let rendered = sample_narinfo().render();
        let no_compression: String = rendered
            .lines()
            .filter(|line| !line.starts_with("Compression:"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(NarInfo::parse(&no_compression, &limits).is_err());
        let bad_url = sample_narinfo()
            .render()
            .replace("URL: nar/abcdef.nar.zst", "URL: ../etc/passwd");
        assert!(NarInfo::parse(&bad_url, &limits).is_err());
        let duplicate = format!("{}NarSize: 3\n", sample_narinfo().render());
        assert!(NarInfo::parse(&duplicate, &limits).is_err());
        let xz = sample_narinfo()
            .render()
            .replace("Compression: zstd", "Compression: xz");
        assert!(NarInfo::parse(&xz, &limits).is_err());
    }

    #[test]
    fn narinfo_deriver_is_basename_and_maps_to_store_path() {
        let limits = CacheLimits::default();
        let mut info = sample_narinfo();
        info.deriver = Some("0123456789abcdfghijklmnpqrsvwxyz-root.drv".into());
        info.validate(&limits).unwrap();
        let rendered = info.render();
        assert!(rendered.contains("Deriver: 0123456789abcdfghijklmnpqrsvwxyz-root.drv\n"));
        let parsed = NarInfo::parse(&rendered, &limits).unwrap();
        assert_eq!(parsed.deriver, info.deriver);
        assert_eq!(
            parsed.deriver_store_path().unwrap().as_deref(),
            Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root.drv")
        );
        let mut bad = info;
        bad.deriver = Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root.drv".into());
        assert!(bad.validate(&limits).is_err());
    }

    #[test]
    fn nix_cache_info_renders_and_parses() {
        let info = NixCacheInfo::default();
        assert_eq!(
            info.render().unwrap(),
            "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\n"
        );
        assert_eq!(NixCacheInfo::parse(&info.render().unwrap()).unwrap(), info);
        assert!(NixCacheInfo {
            store_dir: "/other".into(),
            ..info
        }
        .validate()
        .is_err());
    }
}
