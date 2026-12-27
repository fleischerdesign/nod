//! Store-path trust policy: closure page/manifest node signatures and Nix
//! path signature/revocation/CA-exemption verification.

use std::collections::BTreeSet;

use ed25519_dalek::{Signature as DalekSignature, Verifier, VerifyingKey};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::NodeId;
use crate::store_path::ca::{verify_manifest_ca_static, CaBinding};

/// Result of trust verification when a flat/text CA path may still need a
/// content-digest proof before import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestTrustOutcome {
    /// Node signature/trust and Nix signature (or verified CA exemption) pass.
    Verified,
    /// Node/manifest binding passed; flat/text CA exemption requires the
    /// caller to verify the root-file content digest before import.
    PendingCaContent(CaBinding),
}
use crate::store_path::closure::{StoreClosureEntry, StoreClosurePage};
use crate::store_path::error::StorePathError;
use crate::store_path::manifest::StorePathManifest;
use crate::store_path::path::{
    parse_nix_public_key, parse_nix_signature, validate_nix_key_name, NixSha256,
};

fn default_true() -> bool {
    true
}

/// Pulling/serving trust policy for core store-path distribution.
///
/// `trusted_nodes` empty denies all pulls by default. Revoked Nix keys always
/// win over trusted keys (including while a rotation overlap is configured).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreTrustPolicy {
    /// Explicit node ids allowed as pull sources (empty denies all).
    #[serde(default)]
    pub trusted_nodes: Vec<NodeId>,
    /// Trusted Nix public keys (`<name>:<base64>`), unique names.
    #[serde(default)]
    pub trusted_nix_keys: Vec<String>,
    /// Revoked Nix keys: `<name>` (all matching) or `<name>:<base64>` pinned.
    #[serde(default)]
    pub revoked_nix_keys: Vec<String>,
    /// Require a valid node signature on closure pages and manifests.
    #[serde(default = "default_true")]
    pub require_manifest_signature: bool,
    /// Require a trusted Nix signature on non-CA paths.
    #[serde(default = "default_true")]
    pub require_nix_signatures: bool,
    /// Exempt content-addressed (`ca` present) paths from Nix signatures.
    #[serde(default = "default_true")]
    pub content_addressed_exempt: bool,
}

impl Default for StoreTrustPolicy {
    fn default() -> Self {
        Self {
            trusted_nodes: Vec::new(),
            trusted_nix_keys: Vec::new(),
            revoked_nix_keys: Vec::new(),
            require_manifest_signature: true,
            require_nix_signatures: true,
            content_addressed_exempt: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Revocation {
    Name(String),
    Pinned { name: String, public_key: [u8; 32] },
}

impl StoreTrustPolicy {
    /// Validates trust material, unique key names and revocation syntax.
    pub fn validate(&self) -> Result<(), StorePathError> {
        let mut node_ids = BTreeSet::new();
        for node in &self.trusted_nodes {
            if !node_ids.insert(*node) {
                return Err(StorePathError::Invalid(
                    "trusted_nodes contains duplicates".into(),
                ));
            }
        }
        let mut key_names = BTreeSet::new();
        for key in &self.trusted_nix_keys {
            let (name, _) = parse_nix_public_key(key)?;
            if !key_names.insert(name.clone()) {
                return Err(StorePathError::Invalid(format!(
                    "trusted_nix_keys contains duplicate key `{name}`"
                )));
            }
        }
        let mut revoked_seen = BTreeSet::new();
        for entry in &self.revoked_nix_keys {
            if !revoked_seen.insert(entry.clone()) {
                return Err(StorePathError::Invalid(
                    "revoked_nix_keys contains duplicates".into(),
                ));
            }
            parse_revocation(entry)?;
        }
        Ok(())
    }

    /// Verifies that `source_node` is explicitly trusted.
    pub fn verify_source_node(&self, source_node: NodeId) -> Result<(), StorePathError> {
        if self.trusted_nodes.is_empty() || !self.trusted_nodes.contains(&source_node) {
            return Err(StorePathError::TrustNode(source_node.to_hex()));
        }
        Ok(())
    }

    /// Verifies a closure page's source trust and node signature.
    pub fn verify_page(
        &self,
        source_node: NodeId,
        page: &StoreClosurePage,
    ) -> Result<(), StorePathError> {
        self.verify_source_node(source_node)?;
        if page.serving_node_id != source_node {
            return Err(StorePathError::TrustSignature(format!(
                "closure page signer {} does not match source node {source_node}",
                page.serving_node_id
            )));
        }
        match &page.signature {
            Some(_) => page.verify_signature(),
            None if self.require_manifest_signature => Err(StorePathError::TrustSignature(
                "closure page signature is required".into(),
            )),
            None => Ok(()),
        }
    }

    /// Verifies a manifest's node signature, source trust, metadata binding to
    /// the verified closure entry, chunk map and Nix signatures/revocation.
    pub fn verify_manifest(
        &self,
        source_node: NodeId,
        manifest: &StorePathManifest,
        expected_entry: &StoreClosureEntry,
    ) -> Result<(), StorePathError> {
        self.verify_manifest_with_required_content(source_node, manifest, expected_entry, None)
    }

    /// Verifies a manifest with an optional verified raw-content digest for
    /// flat/text content-addressed paths.
    pub fn verify_manifest_with_required_content(
        &self,
        source_node: NodeId,
        manifest: &StorePathManifest,
        expected_entry: &StoreClosureEntry,
        content_digest: Option<NixSha256>,
    ) -> Result<(), StorePathError> {
        self.verify_manifest_metadata(source_node, manifest, expected_entry)?;
        self.verify_manifest_nix_signatures_with_content(manifest, content_digest)
    }

    /// Verifies a manifest and returns a pending content proof when a flat or
    /// text `ca` field still needs the verified root-file digest before an
    /// exemption can be granted. All node signature/metadata binding checks
    /// are performed before returning `PendingCaContent`.
    pub fn verify_manifest_deferred_ca(
        &self,
        source_node: NodeId,
        manifest: &StorePathManifest,
        expected_entry: &StoreClosureEntry,
    ) -> Result<ManifestTrustOutcome, StorePathError> {
        self.verify_manifest_metadata(source_node, manifest, expected_entry)?;
        self.validate()?;
        if !self.require_nix_signatures {
            return Ok(ManifestTrustOutcome::Verified);
        }
        if let Some(_ca) = &manifest.ca {
            if self.content_addressed_exempt {
                let binding = verify_manifest_ca_static(manifest).map_err(|error| {
                    StorePathError::TrustNix(format!(
                        "content-addressed binding is invalid: {}",
                        error.detail()
                    ))
                })?;
                match binding {
                    Some(CaBinding::NarHashBound) => return Ok(ManifestTrustOutcome::Verified),
                    Some(CaBinding::NeedsContentProof { .. }) => {
                        return Ok(ManifestTrustOutcome::PendingCaContent(
                            binding.expect("checked Some"),
                        ));
                    }
                    None => {}
                }
            }
        }
        self.verify_manifest_nix_signatures_with_content(manifest, None)?;
        Ok(ManifestTrustOutcome::Verified)
    }

    fn verify_manifest_metadata(
        &self,
        source_node: NodeId,
        manifest: &StorePathManifest,
        expected_entry: &StoreClosureEntry,
    ) -> Result<(), StorePathError> {
        self.verify_source_node(source_node)?;
        if manifest.serving_node_id != source_node {
            return Err(StorePathError::TrustSignature(format!(
                "manifest signer {} does not match source node {source_node}",
                manifest.serving_node_id
            )));
        }
        match &manifest.signature {
            Some(_) => manifest.verify_signature()?,
            None if self.require_manifest_signature => {
                return Err(StorePathError::TrustSignature(
                    "manifest signature is required".into(),
                ))
            }
            None => {}
        }
        if manifest.store_path != expected_entry.path {
            return Err(StorePathError::ManifestMismatch(format!(
                "manifest store_path `{}` does not match closure path `{}`",
                manifest.store_path, expected_entry.path
            )));
        }
        if manifest.references != expected_entry.references {
            return Err(StorePathError::ManifestMismatch(
                "manifest references do not match closure entry".into(),
            ));
        }
        if manifest.deriver != expected_entry.deriver {
            return Err(StorePathError::ManifestMismatch(
                "manifest deriver does not match closure entry".into(),
            ));
        }
        if manifest.nar_hash != expected_entry.nar_hash {
            return Err(StorePathError::ManifestMismatch(
                "manifest nar_hash does not match closure entry".into(),
            ));
        }
        if manifest.nar_size != expected_entry.nar_size {
            return Err(StorePathError::ManifestMismatch(
                "manifest nar_size does not match closure entry".into(),
            ));
        }
        if manifest.ca != expected_entry.ca {
            return Err(StorePathError::ManifestMismatch(
                "manifest ca field does not match closure entry".into(),
            ));
        }
        Ok(())
    }

    /// Verifies a pending flat/text content-address proof before import or
    /// acceptance.
    pub fn verify_pending_ca_content(
        &self,
        pending: CaBinding,
        content_digest: NixSha256,
    ) -> Result<(), StorePathError> {
        pending
            .verify_content_digest(content_digest)
            .map_err(|error| {
                StorePathError::TrustNix(format!(
                    "content-addressed path content proof failed: {}",
                    error.detail()
                ))
            })
    }

    /// Verifies Nix signatures on a manifest under this policy (CA exemption
    /// and revocation rules included). Flat/text CA paths fail closed unless
    /// a verified content digest is supplied via
    /// [`Self::verify_manifest_nix_signatures_with_content`].
    pub fn verify_manifest_nix_signatures(
        &self,
        manifest: &StorePathManifest,
    ) -> Result<(), StorePathError> {
        self.verify_manifest_nix_signatures_with_content(manifest, None)
    }

    /// Verifies Nix signatures with an optional verified raw-content digest
    /// for flat/text CA paths.
    pub fn verify_manifest_nix_signatures_with_content(
        &self,
        manifest: &StorePathManifest,
        content_digest: Option<NixSha256>,
    ) -> Result<(), StorePathError> {
        self.validate()?;
        if !self.require_nix_signatures {
            return Ok(());
        }
        if let Some(_ca) = &manifest.ca {
            if self.content_addressed_exempt {
                let binding = verify_manifest_ca_static(manifest).map_err(|error| {
                    StorePathError::TrustNix(format!(
                        "content-addressed binding is invalid: {}",
                        error.detail()
                    ))
                })?;
                match binding {
                    Some(CaBinding::NarHashBound) => return Ok(()),
                    Some(CaBinding::NeedsContentProof { .. }) => {
                        let binding = binding.expect("checked Some");
                        let Some(digest) = content_digest else {
                            return Err(StorePathError::TrustNix(format!(
                                "content-addressed path `{}` requires a verified content digest",
                                manifest.store_path
                            )));
                        };
                        self.verify_pending_ca_content(binding, digest)?;
                        return Ok(());
                    }
                    None => {}
                }
            }
        }
        let fingerprint = manifest.fingerprint()?;
        match verify_nix_signatures_with_revocation(
            &fingerprint,
            &manifest.sigs,
            &self.trusted_nix_keys,
            &self.revoked_nix_keys,
        )? {
            NixSignatureVerification::Trusted => Ok(()),
            NixSignatureVerification::Revoked => {
                Err(StorePathError::TrustNixRevoked(manifest.store_path.clone()))
            }
            NixSignatureVerification::MissingOrUntrusted => {
                Err(StorePathError::TrustNix(manifest.store_path.clone()))
            }
        }
    }

    /// Convenience helper for verifying a standalone Nix fingerprint with this
    /// policy's key and revocation lists.
    pub fn verify_nix_fingerprint(
        &self,
        fingerprint: &str,
        sigs: &[String],
        ca_exempt: bool,
    ) -> Result<(), StorePathError> {
        if !self.require_nix_signatures || (ca_exempt && self.content_addressed_exempt) {
            return Ok(());
        }
        self.validate()?;
        match verify_nix_signatures_with_revocation(
            fingerprint,
            sigs,
            &self.trusted_nix_keys,
            &self.revoked_nix_keys,
        )? {
            NixSignatureVerification::Trusted => Ok(()),
            NixSignatureVerification::Revoked => {
                Err(StorePathError::TrustNixRevoked("revoked Nix key".into()))
            }
            NixSignatureVerification::MissingOrUntrusted => {
                Err(StorePathError::TrustNix("no trusted Nix signature".into()))
            }
        }
    }
}

fn parse_revocation(entry: &str) -> Result<Revocation, StorePathError> {
    if entry.contains(':') {
        let (name, public_key) = parse_nix_public_key(entry)?;
        Ok(Revocation::Pinned { name, public_key })
    } else {
        validate_nix_key_name(entry)?;
        Ok(Revocation::Name(entry.to_string()))
    }
}

/// Result of evaluating Nix signatures for one fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NixSignatureVerification {
    /// At least one signature verified under a trusted, non-revoked key.
    Trusted,
    /// No trusted non-revoked signature verified and no revoked signature was
    /// found.
    MissingOrUntrusted,
    /// At least one signature was made by a revoked key and none by a trusted
    /// non-revoked key.
    Revoked,
}

/// Shared Nix signature verification with revocation (used by core trust and,
/// after the cache migration, cache trust policy).
///
/// A revoked key never counts even when also present in `trusted_nix_keys`.
/// Pinned revocations match exact `<name>:<base64>` keys (rotation overlap);
/// name-only revocations revoke every key with that name.
pub fn verify_nix_signatures_with_revocation(
    fingerprint: &str,
    sigs: &[String],
    trusted_nix_keys: &[String],
    revoked_nix_keys: &[String],
) -> Result<NixSignatureVerification, StorePathError> {
    let mut trusted = Vec::with_capacity(trusted_nix_keys.len());
    let mut trusted_names = BTreeSet::new();
    for key in trusted_nix_keys {
        let (name, bytes) = parse_nix_public_key(key)?;
        if !trusted_names.insert(name.clone()) {
            return Err(StorePathError::Invalid(format!(
                "trusted_nix_keys contains duplicate key `{name}`"
            )));
        }
        let verifying = VerifyingKey::from_bytes(&bytes).map_err(|_| {
            StorePathError::Invalid("trusted Nix public key is not an Ed25519 point".into())
        })?;
        trusted.push((name, bytes, verifying));
    }
    let mut revocations = Vec::with_capacity(revoked_nix_keys.len());
    for entry in revoked_nix_keys {
        revocations.push(parse_revocation(entry)?);
    }
    let revoked_by_name: BTreeSet<&str> = revocations
        .iter()
        .filter_map(|revocation| match revocation {
            Revocation::Name(name) => Some(name.as_str()),
            Revocation::Pinned { .. } => None,
        })
        .collect();
    let pinned_keys: Vec<(String, [u8; 32], Option<VerifyingKey>)> = revocations
        .iter()
        .filter_map(|revocation| match revocation {
            Revocation::Pinned { name, public_key } => {
                let verifying = VerifyingKey::from_bytes(public_key).ok();
                Some((name.clone(), *public_key, verifying))
            }
            Revocation::Name(_) => None,
        })
        .collect();
    // Trusted keys that are themselves revoked (by name or exact pinned key)
    // must never count.
    let effective_trusted: Vec<(&str, VerifyingKey)> = trusted
        .iter()
        .filter_map(|(name, bytes, verifying)| {
            if revoked_by_name.contains(name.as_str()) {
                return None;
            }
            if pinned_keys
                .iter()
                .any(|(revoked_name, revoked_key, _)| revoked_name == name && revoked_key == bytes)
            {
                return None;
            }
            Some((name.as_str(), *verifying))
        })
        .collect();

    let mut saw_revoked = false;
    for signature in sigs {
        // Malformed signatures fail closed as a Nix signature trust error.
        let (sig_name, sig_bytes) = parse_nix_signature(signature).map_err(|error| {
            StorePathError::TrustNix(format!("malformed Nix signature: {error}"))
        })?;
        let dalek = DalekSignature::from_bytes(&sig_bytes);
        let mut signature_revoked = revoked_by_name.contains(sig_name.as_str());
        if !signature_revoked {
            for (revoked_name, _, verifying) in &pinned_keys {
                if revoked_name != &sig_name {
                    continue;
                }
                if let Some(verifying) = verifying {
                    if verifying.verify(fingerprint.as_bytes(), &dalek).is_ok() {
                        signature_revoked = true;
                        break;
                    }
                }
            }
        }
        if signature_revoked {
            saw_revoked = true;
            continue;
        }
        for (trusted_name, verifying) in &effective_trusted {
            if *trusted_name != sig_name.as_str() {
                continue;
            }
            if verifying.verify(fingerprint.as_bytes(), &dalek).is_ok() {
                return Ok(NixSignatureVerification::Trusted);
            }
        }
    }
    if saw_revoked {
        Ok(NixSignatureVerification::Revoked)
    } else {
        Ok(NixSignatureVerification::MissingOrUntrusted)
    }
}

/// Convenience for cache callers: verify a path fingerprint against trusted
/// keys with no revocation entries.
pub fn verify_nix_path_fingerprint(
    fingerprint: &str,
    sigs: &[String],
    trusted_nix_keys: &[String],
) -> Result<bool, StorePathError> {
    match verify_nix_signatures_with_revocation(fingerprint, sigs, trusted_nix_keys, &[])? {
        NixSignatureVerification::Trusted => Ok(true),
        NixSignatureVerification::MissingOrUntrusted | NixSignatureVerification::Revoked => {
            Ok(false)
        }
    }
}

/// Computes a Nix path fingerprint for a closure entry.
pub fn closure_entry_fingerprint(entry: &StoreClosureEntry) -> Result<String, StorePathError> {
    crate::store_path::path::store_path_fingerprint(
        &entry.path,
        entry.nar_hash,
        entry.nar_size,
        &entry.references,
    )
}

/// Helper to build a manifest fingerprint from raw fields.
pub fn manifest_fingerprint(
    store_path: &str,
    nar_hash: NixSha256,
    nar_size: u64,
    references: &[String],
) -> Result<String, StorePathError> {
    crate::store_path::path::store_path_fingerprint(store_path, nar_hash, nar_size, references)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::nix::NixSigningKey;
    use crate::store_path::manifest::{ChunkingSpec, StorePathManifest, StorePathMetadata};
    use crate::time::from_unix_secs;

    fn node_key(seed: u8) -> crate::identity::NodeKeypair {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32])
    }

    const PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";

    fn entry() -> StoreClosureEntry {
        StoreClosureEntry {
            path: PATH.into(),
            references: Vec::new(),
            deriver: None,
            nar_hash: NixSha256::of_bytes(b"nar"),
            nar_size: 10,
            sigs: Vec::new(),
            ca: None,
            content_addressed: false,
        }
    }

    fn manifest_for(entry: &StoreClosureEntry) -> StorePathManifest {
        let metadata = StorePathMetadata {
            store_path: entry.path.clone(),
            nar_hash: entry.nar_hash,
            nar_size: entry.nar_size,
            references: entry.references.clone(),
            deriver: entry.deriver.clone(),
            ca: entry.ca.clone(),
            signatures: entry.sigs.clone(),
        };
        let chunks = vec![crate::store_path::manifest::NarChunk {
            content_hash: crate::artifact::ArtifactHash::of_bytes(b"chunk"),
            offset: 0,
            raw_len: entry.nar_size,
        }];
        StorePathManifest::from_metadata(
            &metadata,
            ChunkingSpec {
                min: 64,
                avg: 128,
                max: 512,
            },
            chunks,
            Default::default(),
            node_key(1).node_id(),
            from_unix_secs(1_700_000_000),
        )
    }

    fn nix_key(name: &str) -> (NixSigningKey, String) {
        // Deterministic Nix secret key encoded as name:+base64(seed||public).
        let seed = [9u8; 32];
        let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
        let public = signing.verifying_key().to_bytes();
        let mut secret = [0u8; 64];
        secret[..32].copy_from_slice(&seed);
        secret[32..].copy_from_slice(&public);
        let raw = format!(
            "{name}:{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, secret)
        );
        let key = NixSigningKey::parse(&raw).unwrap();
        let public_key = key.public_key();
        (key, public_key)
    }

    fn trust_with_node(node: NodeId) -> StoreTrustPolicy {
        StoreTrustPolicy {
            trusted_nodes: vec![node],
            ..Default::default()
        }
    }

    fn signed_manifest(entry: &StoreClosureEntry, signer_seed: u8) -> StorePathManifest {
        let mut manifest = manifest_for(entry);
        manifest.sign(&node_key(signer_seed)).unwrap();
        manifest
    }

    #[test]
    fn trust_policy_validation_rejects_duplicates_and_bad_keys() {
        let mut policy = StoreTrustPolicy::default();
        policy.validate().unwrap();
        policy.trusted_nix_keys = vec!["a:AAAA".into(), "a:BBBB".into()];
        // parse first fails for short base64, ensure malformed is rejected.
        assert!(policy.validate().is_err());
        let (_, public) = nix_key("test-1");
        policy.trusted_nix_keys = vec![public.clone(), public];
        assert!(policy.validate().is_err());
        let policy = StoreTrustPolicy {
            revoked_nix_keys: vec!["bad name".into()],
            ..Default::default()
        };
        assert!(policy.validate().is_err());
    }

    #[test]
    fn page_trust_checks_source_and_signature() {
        let page = StoreClosurePage {
            version: 1,
            request_id: "req-1".into(),
            root: PATH.into(),
            closure_digest: crate::artifact::ArtifactHash::of_bytes(b"d"),
            page_index: 0,
            offset: 0,
            total_paths: 1,
            entries: vec![entry()],
            next_offset: None,
            complete: true,
            serving_node_id: node_key(1).node_id(),
            signature: None,
        };
        let mut page = page;
        page.sign(&node_key(1)).unwrap();
        let policy = trust_with_node(node_key(1).node_id());
        policy.verify_page(node_key(1).node_id(), &page).unwrap();

        // Untrusted source fails before signature checks.
        let err = policy
            .verify_page(node_key(2).node_id(), &page)
            .unwrap_err();
        assert_eq!(err.code(), "store.trust.node");

        // Wrong signer fails signature trust.
        let mut wrong = page.clone();
        wrong.serving_node_id = node_key(2).node_id();
        wrong.signature = page.signature;
        assert_eq!(
            policy
                .verify_page(node_key(1).node_id(), &wrong)
                .unwrap_err()
                .code(),
            "store.trust.signature"
        );

        // Missing signature fails when required, accepted when disabled.
        let mut unsigned = page.clone();
        unsigned.signature = None;
        assert_eq!(
            policy
                .verify_page(node_key(1).node_id(), &unsigned)
                .unwrap_err()
                .code(),
            "store.trust.signature"
        );
        let mut permissive = policy.clone();
        permissive.require_manifest_signature = false;
        permissive
            .verify_page(node_key(1).node_id(), &unsigned)
            .unwrap();
    }

    #[test]
    fn manifest_trust_checks_signature_binding_and_tamper() {
        let entry = entry();
        let manifest = signed_manifest(&entry, 1);
        let mut policy = trust_with_node(node_key(1).node_id());
        policy.require_nix_signatures = false;
        policy
            .verify_manifest(node_key(1).node_id(), &manifest, &entry)
            .unwrap();

        assert_eq!(
            policy
                .verify_manifest(node_key(2).node_id(), &manifest, &entry)
                .unwrap_err()
                .code(),
            "store.trust.node"
        );

        let mut tampered = manifest.clone();
        tampered.nar_size += 1;
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &tampered, &entry)
                .unwrap_err()
                .code(),
            "store.trust.signature"
        );

        let mut other = entry.clone();
        other.nar_size += 1;
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &manifest, &other)
                .unwrap_err()
                .code(),
            "store.manifest.mismatch"
        );

        let mut missing = manifest;
        missing.signature = None;
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &missing, &entry)
                .unwrap_err()
                .code(),
            "store.trust.signature"
        );
    }

    #[test]
    fn nix_signature_matrix_trust_revocation_rotation_and_ca() {
        let (key, public) = nix_key("test-1");
        let mut entry = entry();
        let fingerprint = closure_entry_fingerprint(&entry).unwrap();
        let mut manifest = manifest_for(&entry);
        manifest.sigs = vec![key.sign_fingerprint(&fingerprint)];
        manifest.sign(&node_key(1)).unwrap();
        entry.sigs = manifest.sigs.clone();

        // Missing Nix signature -> store.trust.nix
        let mut policy = trust_with_node(node_key(1).node_id());
        policy.trusted_nix_keys = vec![public.clone()];
        let missing_sig = StorePathManifest {
            sigs: Vec::new(),
            signature: None,
            ..manifest.clone()
        };
        let mut missing_sig = missing_sig;
        missing_sig.sign(&node_key(1)).unwrap();
        let mut missing_entry = entry.clone();
        missing_entry.sigs = Vec::new();
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &missing_sig, &missing_entry)
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );

        // Trusted signature succeeds.
        policy
            .verify_manifest(node_key(1).node_id(), &manifest, &entry)
            .unwrap();

        // Untrusted key (different trusted list) fails.
        let (_, other_public) = nix_key("test-2");
        let mut untrusted = policy.clone();
        untrusted.trusted_nix_keys = vec![other_public];
        assert_eq!(
            untrusted
                .verify_manifest(node_key(1).node_id(), &manifest, &entry)
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );

        // Name revocation wins even if key also trusted.
        let mut revoked = policy.clone();
        revoked.revoked_nix_keys = vec!["test-1".into()];
        assert_eq!(
            revoked
                .verify_manifest(node_key(1).node_id(), &manifest, &entry)
                .unwrap_err()
                .code(),
            "store.trust.nix.revoked"
        );

        // Pinned revocation matches exact key.
        let mut pinned = policy.clone();
        pinned.revoked_nix_keys = vec![public.clone()];
        assert_eq!(
            pinned
                .verify_manifest(node_key(1).node_id(), &manifest, &entry)
                .unwrap_err()
                .code(),
            "store.trust.nix.revoked"
        );

        // Rotation: old key pinned-revoked, new key trusted and signs.
        let (new_key, new_public) = nix_key("test-2");
        let rotated = StoreTrustPolicy {
            trusted_nodes: vec![node_key(1).node_id()],
            trusted_nix_keys: vec![public.clone(), new_public],
            revoked_nix_keys: vec![public],
            ..Default::default()
        };
        let fingerprint = closure_entry_fingerprint(&entry).unwrap();
        let mut rotated_manifest = manifest_for(&entry);
        rotated_manifest.sigs = vec![
            key.sign_fingerprint(&fingerprint),
            new_key.sign_fingerprint(&fingerprint),
        ];
        rotated_manifest.sign(&node_key(1)).unwrap();
        let mut rotated_entry = entry.clone();
        rotated_entry.sigs = rotated_manifest.sigs.clone();
        rotated
            .verify_manifest(node_key(1).node_id(), &rotated_manifest, &rotated_entry)
            .unwrap();

        // New key alone under pinned old-key revocation succeeds.
        rotated_manifest.sigs = vec![new_key.sign_fingerprint(&fingerprint)];
        rotated_manifest.sign(&node_key(1)).unwrap();
        rotated_entry.sigs = rotated_manifest.sigs.clone();
        rotated
            .verify_manifest(node_key(1).node_id(), &rotated_manifest, &rotated_entry)
            .unwrap();

        // CA path exempt when configured, still requires signature if exemption off.
        let ca_nar_hash = NixSha256::of_bytes(b"ca-nar-bytes");
        let ca = format!("fixed:r:{}", ca_nar_hash.to_narinfo());
        let ca_path =
            crate::store_path::derive_ca_store_path(&ca, "ca-root", &[], ca_nar_hash).unwrap();
        let mut ca_entry = entry.clone();
        ca_entry.path = ca_path;
        ca_entry.nar_hash = ca_nar_hash;
        ca_entry.nar_size = 10;
        ca_entry.references = Vec::new();
        ca_entry.ca = Some(ca.clone());
        ca_entry.content_addressed = true;
        let mut ca_manifest = manifest_for(&ca_entry);
        ca_manifest.sigs = Vec::new();
        ca_manifest.sign(&node_key(1)).unwrap();
        policy
            .verify_manifest(node_key(1).node_id(), &ca_manifest, &ca_entry)
            .unwrap();
        let mut strict = policy.clone();
        strict.content_addressed_exempt = false;
        assert_eq!(
            strict
                .verify_manifest(node_key(1).node_id(), &ca_manifest, &ca_entry)
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );

        // Forged/mismatched CA fields fail closed under require_nix_signatures.
        let mut forged_entry = ca_entry.clone();
        forged_entry.nar_hash = NixSha256::of_bytes(b"other-nar");
        let mut forged_manifest = manifest_for(&forged_entry);
        forged_manifest.sigs = Vec::new();
        forged_manifest.sign(&node_key(1)).unwrap();
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &forged_manifest, &forged_entry)
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );
        // Valid grammar but wrong store path derivation fails closed.
        let mut wrong_path_entry = ca_entry.clone();
        wrong_path_entry.path = PATH.into();
        let mut wrong_path_manifest = manifest_for(&wrong_path_entry);
        wrong_path_manifest.sigs = Vec::new();
        wrong_path_manifest.sign(&node_key(1)).unwrap();
        assert_eq!(
            policy
                .verify_manifest(
                    node_key(1).node_id(),
                    &wrong_path_manifest,
                    &wrong_path_entry
                )
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );

        // Flat/text CA paths require a verified content digest; unverified
        // source strings never grant an exemption.
        let content_digest = NixSha256::of_bytes(b"flat-file-bytes");
        let flat_ca = format!("fixed:{}", content_digest.to_narinfo());
        let flat_path = crate::store_path::derive_ca_store_path(
            &flat_ca,
            "flat",
            &[],
            NixSha256::of_bytes(b"nar"),
        )
        .unwrap();
        let mut flat_entry = entry.clone();
        flat_entry.path = flat_path;
        flat_entry.references = Vec::new();
        flat_entry.nar_hash = NixSha256::of_bytes(b"nar");
        flat_entry.nar_size = 10;
        flat_entry.ca = Some(flat_ca);
        flat_entry.content_addressed = true;
        let mut flat_manifest = manifest_for(&flat_entry);
        flat_manifest.sigs = Vec::new();
        flat_manifest.sign(&node_key(1)).unwrap();
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &flat_manifest, &flat_entry)
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );
        policy
            .verify_manifest_with_required_content(
                node_key(1).node_id(),
                &flat_manifest,
                &flat_entry,
                Some(content_digest),
            )
            .unwrap();
        assert!(policy
            .verify_manifest_with_required_content(
                node_key(1).node_id(),
                &flat_manifest,
                &flat_entry,
                Some(NixSha256::of_bytes(b"wrong-content")),
            )
            .is_err());
    }

    #[test]
    fn malformed_signature_fails_closed() {
        let mut manifest = manifest_for(&entry());
        manifest.sigs = vec!["test-1:not-base64".into()];
        manifest.sign(&node_key(1)).unwrap();
        let policy = StoreTrustPolicy {
            trusted_nodes: vec![node_key(1).node_id()],
            trusted_nix_keys: vec![nix_key("test-1").1],
            ..Default::default()
        };
        let mut entry = entry();
        entry.sigs = manifest.sigs.clone();
        assert_eq!(
            policy
                .verify_manifest(node_key(1).node_id(), &manifest, &entry)
                .unwrap_err()
                .code(),
            "store.trust.nix"
        );
    }
}
