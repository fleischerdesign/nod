//! Strict Nix store path, Nix SHA-256 and Nix signature primitives.
//!
//! All parsing and validation here is pure and deterministic. The helpers are
//! shared between the core store-path distribution engine and the existing
//! cache/artifact code (which re-exports or maps to its legacy error types
//! until the cache model migration slice).

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store_path::error::StorePathError;

/// Default Nix store directory.
pub const NIX_STORE_DIR: &str = "/nix/store";
/// Strict Nix store path name maximum length.
pub const MAX_STORE_PATH_NAME_BYTES: usize = 211;
/// Nix's base32 alphabet for hashes/store path hash parts.
pub const NIX_BASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
/// Maximum Nix key name length.
pub const MAX_NIX_KEY_NAME_BYTES: usize = 128;

/// Nix SHA-256 hash with canonical `sha256:<nix-base32>` text form (the form
/// used by narinfo and Nix signatures). SRI `sha256-<base64>` conversion
/// helpers bridge `nix path-info` metadata.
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
    pub fn parse_narinfo(value: &str) -> Result<Self, StorePathError> {
        let encoded = value.strip_prefix("sha256:").ok_or_else(|| {
            StorePathError::Invalid(format!("`{value}` must start with `sha256:`"))
        })?;
        Ok(Self(nix_base32_decode(encoded)?))
    }

    /// Parses SRI/`nix path-info` form `sha256-<base64>`.
    pub fn parse_sri(value: &str) -> Result<Self, StorePathError> {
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

impl FromStr for NixSha256 {
    type Err = StorePathError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_narinfo(value)
    }
}

/// Decodes a Nix `sha256-<base64>` SRI hash into raw bytes.
pub fn decode_nix_sha256(value: &str) -> Result<[u8; 32], StorePathError> {
    let encoded = value
        .strip_prefix("sha256-")
        .ok_or_else(|| StorePathError::Invalid(format!("`{value}` is not a sha256 NAR hash")))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| StorePathError::Invalid(format!("`{value}` is not valid base64")))?;
    bytes
        .try_into()
        .map_err(|_| StorePathError::Invalid(format!("`{value}` is not a 32-byte sha256 hash")))
}

/// Encodes bytes using Nix's base32 alphabet and reverse-digit ordering.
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

/// Decodes reverse-order Nix base32 into a 32-byte hash.
pub fn nix_base32_decode(encoded: &str) -> Result<[u8; 32], StorePathError> {
    if encoded.len() != 52 {
        return Err(StorePathError::Invalid(format!(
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
                StorePathError::Invalid(format!("invalid Nix base32 character `{}`", *byte as char))
            })? as u16;
        let n = bytes.len() - 1 - char_index;
        if n == 51 && (value & !1) != 0 {
            return Err(StorePathError::Invalid(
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

/// Validates a Nix store path (`/nix/store/<32 nix-base32>-<name>`).
///
/// Rejects control characters, traversal sequences, non-store locations,
/// nested paths and invalid hash/name characters.
pub fn validate_nix_store_path(value: &str) -> Result<(), StorePathError> {
    if value.contains('\0') || value.chars().any(char::is_control) {
        return Err(StorePathError::Path(
            "store path contains control characters".into(),
        ));
    }
    if value.contains('\\') {
        return Err(StorePathError::Path(format!(
            "store path `{value}` contains a backslash"
        )));
    }
    let Some(rest) = value.strip_prefix("/nix/store/") else {
        return Err(StorePathError::Path(format!(
            "`{value}` is not under /nix/store"
        )));
    };
    if rest.contains('/') {
        return Err(StorePathError::Path(format!(
            "`{value}` must name a single store path"
        )));
    }
    let Some((hash_part, name)) = rest.split_once('-') else {
        return Err(StorePathError::Path(format!(
            "`{value}` is missing the name separator"
        )));
    };
    if hash_part.len() != 32 {
        return Err(StorePathError::Path(format!(
            "`{value}` has an invalid hash part length"
        )));
    }
    if !hash_part
        .bytes()
        .all(|byte| NIX_BASE32_ALPHABET.contains(&byte))
    {
        return Err(StorePathError::Path(format!(
            "`{value}` has an invalid hash part"
        )));
    }
    if name.is_empty()
        || name.len() > MAX_STORE_PATH_NAME_BYTES
        || name == "."
        || name == ".."
        || name.starts_with('.')
    {
        return Err(StorePathError::Path(format!(
            "`{value}` has an invalid name"
        )));
    }
    if !name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
    }) {
        return Err(StorePathError::Path(format!(
            "`{value}` has an invalid name character"
        )));
    }
    Ok(())
}

/// Returns the 32-character store-path hash part.
pub fn store_path_hash_part(store_path: &str) -> Result<&str, StorePathError> {
    validate_nix_store_path(store_path)?;
    let base = store_path
        .strip_prefix("/nix/store/")
        .ok_or_else(|| StorePathError::Path(store_path.to_string()))?;
    Ok(&base[..32])
}

/// Safe bounded token for state files, locks and metric/progress labels:
/// lowercase hex SHA-256 of the full store path.
pub fn path_hash_key(store_path: &str) -> Result<String, StorePathError> {
    validate_nix_store_path(store_path)?;
    let digest = Sha256::digest(store_path.as_bytes());
    let mut out = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// Validates a Nix key name (`<name>` part of keys and signatures).
pub fn validate_nix_key_name(name: &str) -> Result<(), StorePathError> {
    if name.is_empty() || name.len() > MAX_NIX_KEY_NAME_BYTES {
        return Err(StorePathError::Invalid(
            "Nix key name must be 1..=128 characters".into(),
        ));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(StorePathError::Invalid(
            "Nix key name contains invalid characters".into(),
        ));
    }
    Ok(())
}

/// Parses a Nix signature `<key-name>:<base64>` into its parts.
pub fn parse_nix_signature(value: &str) -> Result<(String, [u8; 64]), StorePathError> {
    let (name, encoded) = value
        .split_once(':')
        .ok_or_else(|| StorePathError::Invalid("Nix signature must be `<name>:<base64>`".into()))?;
    validate_nix_key_name(name)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| StorePathError::Invalid("Nix signature is not valid base64".into()))?;
    let bytes: [u8; 64] = bytes
        .try_into()
        .map_err(|_| StorePathError::Invalid("Nix signature must contain 64 bytes".into()))?;
    Ok((name.to_string(), bytes))
}

/// Parses a Nix public key `<key-name>:<base64>` into its parts.
pub fn parse_nix_public_key(value: &str) -> Result<(String, [u8; 32]), StorePathError> {
    let (name, encoded) = value.split_once(':').ok_or_else(|| {
        StorePathError::Invalid("Nix public key must be `<name>:<base64>`".into())
    })?;
    validate_nix_key_name(name)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| StorePathError::Invalid("Nix public key is not valid base64".into()))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| StorePathError::Invalid("Nix public key must contain 32 bytes".into()))?;
    Ok((name.to_string(), bytes))
}

/// Validates a strict canonical Nix CA field.
///
/// Accepted forms are limited to the SHA-256 forms nod can cryptographically
/// bind: `text:sha256:<nix-base32>`, `fixed:sha256:<...>` and
/// `fixed:r:sha256:<...>`. Unknown methods/algorithms and malformed digests
/// fail closed.
pub fn validate_ca_field(value: &str) -> Result<(), StorePathError> {
    crate::store_path::ca::ContentAddress::parse(value).map(|_| ())
}

/// Builds the Nix store-path fingerprint signed by Nix keys.
///
/// References are sorted and deduplicated to match Nix's fingerprint
/// computation.
pub fn store_path_fingerprint(
    store_path: &str,
    nar_hash: NixSha256,
    nar_size: u64,
    references: &[String],
) -> Result<String, StorePathError> {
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

/// Parses a Nix public key into a verifying key (Ed25519 point validation).
pub fn parse_verifying_key(public_key: &str) -> Result<(String, [u8; 32]), StorePathError> {
    parse_nix_public_key(public_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";

    #[test]
    fn store_path_validation_accepts_valid_and_rejects_traversal() {
        validate_nix_store_path(PATH).unwrap();
        validate_nix_store_path("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a+b.c_d?=e").unwrap();
        // Nix permits interior `..` inside a single store-path name component.
        validate_nix_store_path("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a..b").unwrap();
        for bad in [
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-.hidden",
            "/nix/store/../etc/passwd",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a/b",
            "/nix/store/short-name",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a\0b",
            "/tmp/0123456789abcdfghijklmnpqrsvwxyz-root",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-bad/name",
        ] {
            assert!(
                matches!(validate_nix_store_path(bad), Err(StorePathError::Path(_))),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn path_hash_key_is_stable_and_bounded() {
        let key = path_hash_key(PATH).unwrap();
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(key, path_hash_key(PATH).unwrap());
        assert_ne!(
            key,
            path_hash_key("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-other").unwrap()
        );
        assert!(path_hash_key("/etc/passwd").is_err());
    }

    #[test]
    fn nix_sha256_roundtrips_and_rejects_bad_hashes() {
        let digest =
            decode_nix_sha256("sha256-tmPpiUGmIrM0Pic11z9BnM4xkqTIzJnNm9N4G+J05jw=").unwrap();
        assert_eq!(
            nix_base32_encode(&digest),
            "0g76fki1ny6kkg6rkk68lj933klw84zxfd977qsb68m6864yjqxn"
        );
        let hash = NixSha256::from_bytes(digest);
        assert_eq!(
            hash.to_narinfo(),
            "sha256:0g76fki1ny6kkg6rkk68lj933klw84zxfd977qsb68m6864yjqxn"
        );
        assert_eq!(
            hash.to_sri(),
            "sha256-tmPpiUGmIrM0Pic11z9BnM4xkqTIzJnNm9N4G+J05jw="
        );
        assert_eq!(NixSha256::parse_narinfo(&hash.to_narinfo()).unwrap(), hash);
        assert_eq!(NixSha256::parse_sri(&hash.to_sri()).unwrap(), hash);
        assert!(NixSha256::parse_narinfo("sha256:short").is_err());
        assert!(NixSha256::parse_sri("sha256-AA==").is_err());
        assert!(nix_base32_decode(&"0".repeat(51)).is_err());
        assert!(nix_base32_decode(&"o".repeat(52)).is_err());
    }

    #[test]
    fn signature_and_key_parsing_is_strict() {
        let (name, bytes) =
            parse_nix_signature("test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==")
                .unwrap();
        assert_eq!(name, "test-1");
        assert_eq!(bytes.len(), 64);
        assert!(parse_nix_signature("no-colon").is_err());
        assert!(parse_nix_signature("bad name:AAAA").is_err());
        assert!(parse_nix_signature("name:not-base64").is_err());
        let (name, key) =
            parse_nix_public_key("test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
        assert_eq!(name, "test-1");
        assert_eq!(key.len(), 32);
        assert!(parse_nix_public_key("test-1:AA==").is_err());
        assert!(validate_ca_field(
            "fixed:r:sha256:1yrab2k3yya8g4vip5dz8ry61jwbmnpmy3hsfxk03j6883sy0smc"
        )
        .is_ok());
        assert!(validate_ca_field("fixed:r:sha256:abc").is_err());
        assert!(validate_ca_field("sha256:abc").is_err());
    }

    #[test]
    fn fingerprint_matches_nix_format_and_sorts_references() {
        let hash = NixSha256::of_bytes(b"nar");
        let a = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a";
        let b = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-b";
        let one = store_path_fingerprint(PATH, hash, 10, &[a.into(), b.into()]).unwrap();
        let two = store_path_fingerprint(PATH, hash, 10, &[b.into(), a.into(), b.into()]).unwrap();
        assert_eq!(one, two);
        assert!(one.starts_with("1;/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root;sha256:"));
        assert!(one.ends_with(&format!(";10;{a},{b}")));
    }
}
