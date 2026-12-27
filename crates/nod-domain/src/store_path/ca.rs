//! Strict Nix content-address (`ca`) parsing and cryptographic binding.
//!
//! Nix's `ca` field is not a free-form label: it names a content-addressing
//! method (`text:`, `fixed:` flat, `fixed:r:` recursive NAR) and a SHA-256
//! digest. Exempting a path from Nix signature requirements is only sound when
//! the store path hash is derived from that content address (with the path
//! name and references) and the digest is actually bound to the path content.
//!
//! Verified against Lix 2.95.4 path derivation and metadata; CppNix live
//! verification remains unavailable in this environment, so the pure formula
//! is kept identical to Nix's `makeStorePath` / `makeFixedOutputPathFromCA`.

use sha2::{Digest, Sha256};

use crate::store_path::closure::StoreClosureEntry;
use crate::store_path::error::StorePathError;
use crate::store_path::manifest::{StorePathManifest, StorePathMetadata};
use crate::store_path::path::{
    nix_base32_decode, nix_base32_encode, store_path_hash_part, validate_nix_store_path, NixSha256,
};

/// Content-addressing method used by a Nix store path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentAddressKind {
    /// `text:sha256:<content digest>` (flat text ingestion).
    Text,
    /// `fixed:sha256:<content digest>` (flat fixed-output ingestion).
    FixedFlat,
    /// `fixed:r:sha256:<NAR sha256>` (recursive NAR ingestion).
    FixedRecursive,
}

impl ContentAddressKind {
    /// Prefix rendered by Nix for this content-addressing method.
    pub fn prefix(self) -> &'static str {
        match self {
            ContentAddressKind::Text => "text:",
            ContentAddressKind::FixedFlat => "fixed:",
            ContentAddressKind::FixedRecursive => "fixed:r:",
        }
    }
}

/// Strictly parsed Nix content address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentAddress {
    /// Ingestion method.
    pub kind: ContentAddressKind,
    /// SHA-256 digest encoded by the CA field.
    pub digest: NixSha256,
}

impl ContentAddress {
    /// Parses the strict canonical form accepted by nod:
    /// `text:sha256:<52 nix-base32>`, `fixed:sha256:<...>` or
    /// `fixed:r:sha256:<...>`. Other algorithms/methods are rejected
    /// fail-closed because the manifest/NAR hashes are SHA-256.
    pub fn parse(value: &str) -> Result<Self, StorePathError> {
        if value.is_empty()
            || value.len() > 256
            || value.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(StorePathError::Invalid(
                "CA field must be a bounded token without whitespace".into(),
            ));
        }
        let (kind, rest) = if let Some(rest) = value.strip_prefix("fixed:r:") {
            (ContentAddressKind::FixedRecursive, rest)
        } else if let Some(rest) = value.strip_prefix("fixed:") {
            (ContentAddressKind::FixedFlat, rest)
        } else if let Some(rest) = value.strip_prefix("text:") {
            (ContentAddressKind::Text, rest)
        } else {
            return Err(StorePathError::Invalid(format!(
                "CA field `{value}` must be `text:sha256:...`, `fixed:sha256:...` or `fixed:r:sha256:...`"
            )));
        };
        let encoded = rest.strip_prefix("sha256:").ok_or_else(|| {
            StorePathError::Invalid(format!(
                "CA field `{value}` must use the `sha256:<nix-base32>` hash form"
            ))
        })?;
        let digest = nix_base32_decode(encoded)?;
        let canonical = nix_base32_encode(&digest);
        if canonical != encoded {
            return Err(StorePathError::Invalid(
                "CA digest must be canonical nix-base32".into(),
            ));
        }
        Ok(Self {
            kind,
            digest: NixSha256::from_bytes(digest),
        })
    }

    /// Canonical Nix rendering of this content address.
    pub fn render(&self) -> String {
        format!("{}{}", self.kind.prefix(), self.digest.to_narinfo())
    }
}

/// Static result of validating the store-path hash derivation and NAR hash
/// binding of a `ca` field. Flat/text addresses additionally need the root
/// regular-file content digest before they may be trusted/exempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaBinding {
    /// `fixed:r` digest equals the signed NAR hash and path derivation matches.
    NarHashBound,
    /// `text` or flat fixed address: store path derivation matches the
    /// declared CA digest; the caller must prove the content digest matches
    /// the actual NAR/root file bytes before granting an exemption/import.
    NeedsContentProof {
        /// Expected raw content SHA-256 from the CA field.
        expected_digest: NixSha256,
    },
}

impl CaBinding {
    /// Whether content proof is still required before exemption/import.
    pub fn requires_content_proof(&self) -> bool {
        matches!(self, CaBinding::NeedsContentProof { .. })
    }

    /// Verifies the raw root-file content digest for flat/text addresses.
    pub fn verify_content_digest(&self, content_digest: NixSha256) -> Result<(), StorePathError> {
        match self {
            CaBinding::NarHashBound => Ok(()),
            CaBinding::NeedsContentProof { expected_digest } => {
                if &content_digest != expected_digest {
                    return Err(StorePathError::Invalid(format!(
                        "content-addressed field digest {expected_digest} does not match content digest {content_digest}"
                    )));
                }
                Ok(())
            }
        }
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn compress_hash_20(hash: &[u8; 32]) -> [u8; 20] {
    let mut compressed = [0u8; 20];
    for (index, byte) in hash.iter().enumerate() {
        compressed[index % 20] ^= *byte;
    }
    compressed
}

fn make_store_path_hash(type_name: &str, hash_arg: &str, name: &str) -> String {
    let payload = format!("{type_name}:{hash_arg}:/nix/store:{name}");
    let digest = Sha256::digest(payload.as_bytes());
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    let compressed = compress_hash_20(&bytes);
    nix_base32_encode(&compressed)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_bytes(&digest)
}

fn make_type(prefix: &str, others: &[String], self_reference: bool) -> String {
    let mut out = String::from(prefix);
    for reference in others {
        out.push(':');
        out.push_str(reference.as_str());
    }
    if self_reference {
        out.push_str(":self");
    }
    out
}

fn split_store_path(store_path: &str) -> Result<(String, String), StorePathError> {
    validate_nix_store_path(store_path)?;
    let base = store_path
        .strip_prefix("/nix/store/")
        .ok_or_else(|| StorePathError::Path(store_path.to_string()))?;
    let name = base
        .get(33..)
        .ok_or_else(|| StorePathError::Path(store_path.to_string()))?;
    let hash = store_path_hash_part(store_path)?.to_string();
    Ok((hash, name.to_string()))
}

fn normalized_references<'a>(
    store_path: &str,
    references: &'a [String],
) -> Result<(Vec<&'a str>, bool), StorePathError> {
    let mut others: Vec<&str> = Vec::with_capacity(references.len());
    let mut self_reference = false;
    for reference in references {
        validate_nix_store_path(reference)?;
        if reference == store_path {
            self_reference = true;
        } else {
            others.push(reference.as_str());
        }
    }
    others.sort_unstable();
    others.dedup();
    Ok((others, self_reference))
}

fn derived_hash_for_ca(
    address: &ContentAddress,
    name: &str,
    others: &[String],
    self_reference: bool,
    nar_hash: NixSha256,
) -> Result<String, StorePathError> {
    match address.kind {
        ContentAddressKind::FixedRecursive => {
            if address.digest != nar_hash {
                return Err(StorePathError::Invalid(format!(
                    "recursive fixed CA digest {} does not match NAR hash {}",
                    address.digest, nar_hash
                )));
            }
            let type_name = make_type("source", others, self_reference);
            let hash_arg = format!("sha256:{}", hex_bytes(address.digest.as_bytes()));
            Ok(make_store_path_hash(&type_name, &hash_arg, name))
        }
        ContentAddressKind::Text => {
            if self_reference {
                return Err(StorePathError::Invalid(
                    "text content-addressed paths cannot self-reference".into(),
                ));
            }
            let type_name = make_type("text", others, false);
            let hash_arg = format!("sha256:{}", hex_bytes(address.digest.as_bytes()));
            Ok(make_store_path_hash(&type_name, &hash_arg, name))
        }
        ContentAddressKind::FixedFlat => {
            if self_reference || !others.is_empty() {
                return Err(StorePathError::Invalid(
                    "flat fixed-output paths cannot reference other store paths".into(),
                ));
            }
            let payload = format!("fixed:out:sha256:{}:", hex_bytes(address.digest.as_bytes()));
            let inner_digest = sha256_hex(payload.as_bytes());
            Ok(make_store_path_hash(
                "output:out",
                &format!("sha256:{inner_digest}"),
                name,
            ))
        }
    }
}

/// Derives the canonical `/nix/store/<hash>-<name>` path for a CA field,
/// using the same formula as Nix `makeFixedOutputPathFromCA`. Primarily used
/// to build test fixtures and validate the formula against real Nix data.
pub fn derive_ca_store_path(
    ca: &str,
    name: &str,
    references: &[String],
    nar_hash: NixSha256,
) -> Result<String, StorePathError> {
    let address = ContentAddress::parse(ca)?;
    if name.is_empty() || name.len() > crate::store_path::path::MAX_STORE_PATH_NAME_BYTES {
        return Err(StorePathError::Invalid("invalid store path name".into()));
    }
    let synthetic = format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}");
    let (others, self_reference) = normalized_references(&synthetic, references)?;
    let others: Vec<String> = others.into_iter().map(ToOwned::to_owned).collect();
    let hash = derived_hash_for_ca(&address, name, &others, self_reference, nar_hash)?;
    Ok(format!("/nix/store/{hash}-{name}"))
}

/// Validates strict CA syntax, NAR-hash binding for `fixed:r`, and the store
/// path hash derivation against the declared CA value. Flat/text addresses
/// still require [`CaBinding::verify_content_digest`] with the verified root
/// file digest.
pub fn verify_store_path_ca_static(
    store_path: &str,
    references: &[String],
    ca: &str,
    nar_hash: NixSha256,
) -> Result<CaBinding, StorePathError> {
    let address = ContentAddress::parse(ca)?;
    let (actual_hash, name) = split_store_path(store_path)?;
    let (others, self_reference) = normalized_references(store_path, references)?;
    let others: Vec<String> = others.into_iter().map(ToOwned::to_owned).collect();
    let expected_hash = derived_hash_for_ca(&address, &name, &others, self_reference, nar_hash)?;
    if expected_hash != actual_hash {
        return Err(StorePathError::Invalid(format!(
            "store path `{store_path}` hash does not match content-addressed derivation for `{ca}`"
        )));
    }
    match address.kind {
        ContentAddressKind::FixedRecursive => Ok(CaBinding::NarHashBound),
        ContentAddressKind::Text | ContentAddressKind::FixedFlat => {
            Ok(CaBinding::NeedsContentProof {
                expected_digest: address.digest,
            })
        }
    }
}

/// Applies static CA binding validation to a manifest.
pub fn verify_manifest_ca_static(
    manifest: &StorePathManifest,
) -> Result<Option<CaBinding>, StorePathError> {
    let Some(ca) = manifest.ca.as_deref() else {
        return Ok(None);
    };
    verify_store_path_ca_static(
        &manifest.store_path,
        &manifest.references,
        ca,
        manifest.nar_hash,
    )
    .map(Some)
}

/// Applies static CA binding validation to local path metadata.
pub fn verify_metadata_ca_static(
    metadata: &StorePathMetadata,
) -> Result<Option<CaBinding>, StorePathError> {
    let Some(ca) = metadata.ca.as_deref() else {
        return Ok(None);
    };
    verify_store_path_ca_static(
        &metadata.store_path,
        &metadata.references,
        ca,
        metadata.nar_hash,
    )
    .map(Some)
}

/// Applies static CA binding validation to a closure entry.
pub fn verify_closure_entry_ca_static(
    entry: &StoreClosureEntry,
) -> Result<Option<CaBinding>, StorePathError> {
    let Some(ca) = entry.ca.as_deref() else {
        return Ok(None);
    };
    verify_store_path_ca_static(&entry.path, &entry.references, ca, entry.nar_hash).map(Some)
}

/// Verifies that the declared CA field is bound to a verified raw content
/// digest (`text:` or flat `fixed:`) or NAR hash (`fixed:r:`).
pub fn verify_store_path_ca_with_content(
    store_path: &str,
    references: &[String],
    ca: &str,
    nar_hash: NixSha256,
    content_digest: Option<NixSha256>,
) -> Result<CaBinding, StorePathError> {
    let binding = verify_store_path_ca_static(store_path, references, ca, nar_hash)?;
    if let CaBinding::NeedsContentProof { .. } = binding {
        let digest = content_digest.ok_or_else(|| {
            StorePathError::Invalid(
                "flat/text content-addressed path requires a verified content digest".into(),
            )
        })?;
        binding.verify_content_digest(digest)?;
    }
    Ok(binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_path::path::nix_base32_decode;

    // Real Lix path metadata examples (Lix 2.95.4) used to pin the derivation
    // formula.
    const FIXED_RECURSIVE_CA: &str =
        "fixed:r:sha256:1yrab2k3yya8g4vip5dz8ry61jwbmnpmy3hsfxk03j6883sy0smc";
    const FIXED_RECURSIVE_PATH: &str = "/nix/store/h1yz327kjzfwwkc8ryw46d0a1wljvbj9-hostname";
    const FIXED_FLAT_CA: &str = "fixed:sha256:11gdd3b81mj8i0h114qfjjzm8j2rz2mhr9byr0ksjbldli196s3y";
    const FIXED_FLAT_PATH: &str =
        "/nix/store/46y8c8k2s21ldkq3rdq87srkp9bbmiyl-crate-time-macros-0.2.32.tar.gz";

    fn digest_from_ca(ca: &str) -> NixSha256 {
        ContentAddress::parse(ca).unwrap().digest
    }

    #[test]
    fn strict_ca_grammar_rejects_malformed_and_wrong_algo_values() {
        for bad in [
            "",
            "fixed:r:sha256:abc",
            "fixed:r:sha256:000000000000000000000000000000000000000000000000000",
            "fixed:sha256:abc",
            "text:sha256-AAAA",
            "sha256:abc",
            "fixed:git:sha1:0000000000000000000000000000000000000000000000000000",
            "fixed:r:sha512:0000000000000000000000000000000000000000000000000000",
            "fixed:r:sha256:1yrab2k3yya8g4vip5dz8ry61jwbmnpmy3hsfxk03j6883sy0smc ",
        ] {
            assert!(
                ContentAddress::parse(bad).is_err(),
                "malformed CA accepted: {bad}"
            );
        }
        let parsed = ContentAddress::parse(FIXED_RECURSIVE_CA).unwrap();
        assert_eq!(parsed.kind, ContentAddressKind::FixedRecursive);
        assert_eq!(parsed.render(), FIXED_RECURSIVE_CA);
        let parsed = ContentAddress::parse(FIXED_FLAT_CA).unwrap();
        assert_eq!(parsed.kind, ContentAddressKind::FixedFlat);
        assert_eq!(parsed.render(), FIXED_FLAT_CA);
    }

    #[test]
    fn path_derivation_matches_nix_for_fixed_paths() {
        let digest = digest_from_ca(FIXED_RECURSIVE_CA);
        verify_store_path_ca_static(FIXED_RECURSIVE_PATH, &[], FIXED_RECURSIVE_CA, digest).unwrap();
        let binding = verify_store_path_ca_static(
            FIXED_FLAT_PATH,
            &[],
            FIXED_FLAT_CA,
            NixSha256::of_bytes(b"nar"),
        )
        .unwrap();
        assert!(binding.requires_content_proof());
        // Forged CA on a valid path hash is rejected.
        let forged = format!("fixed:sha256:{}", nix_base32_encode(&[7u8; 32]));
        assert!(verify_store_path_ca_static(
            FIXED_FLAT_PATH,
            &[],
            &forged,
            NixSha256::of_bytes(b"nar")
        )
        .is_err());
        // Fixed recursive digest must equal the NAR hash.
        let other = NixSha256::of_bytes(b"other nar");
        assert!(
            verify_store_path_ca_static(FIXED_RECURSIVE_PATH, &[], FIXED_RECURSIVE_CA, other)
                .is_err()
        );
    }

    #[test]
    fn text_ca_content_proof_binds_raw_content_and_references() {
        let content = b"text content";
        let content_digest = NixSha256::of_bytes(content);
        let ca = format!("text:{}", content_digest.to_narinfo());
        let path =
            derive_ca_store_path(&ca, "example.txt", &[], NixSha256::of_bytes(b"nar")).unwrap();
        let binding =
            verify_store_path_ca_static(&path, &[], &ca, NixSha256::of_bytes(b"nar")).unwrap();
        assert!(binding.requires_content_proof());
        binding.verify_content_digest(content_digest).unwrap();
        let wrong = NixSha256::of_bytes(b"different content");
        assert!(binding.verify_content_digest(wrong).is_err());

        let ref_path =
            derive_ca_store_path(&ca, "example.txt", &[], NixSha256::of_bytes(b"nar")).unwrap();
        let other_ref = format!("/nix/store/{}-ref", nix_base32_encode(&[3u8; 20]));
        let with_ref = derive_ca_store_path(
            &ca,
            "example.txt",
            std::slice::from_ref(&other_ref),
            NixSha256::of_bytes(b"nar"),
        )
        .unwrap();
        assert_ne!(with_ref, path);
        assert!(verify_store_path_ca_static(
            &path,
            std::slice::from_ref(&other_ref),
            &ca,
            NixSha256::of_bytes(b"nar")
        )
        .is_err());
        // sanity: decode canonical digest used in test path
        let _ = nix_base32_decode(&format!("{}", content_digest.to_narinfo())[7..]).unwrap();
        let _ = ref_path;
    }
}
