//! Cache signing-key lifecycle, rotation overlap and revocation state.
//!
//! Only key identifiers, public keys and lifecycle metadata are stored here.
//! Private key material lives exclusively in the configured signer adapter
//! (`FileCacheSigner` files with mode 0600) and is never serialized, logged,
//! audited or exposed through reports/schemas.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactError;
use crate::cache::errors::{parse_nix_public_key, validate_nix_store_path};
use crate::time::Timestamp;

/// Version of persisted per-namespace key lifecycle state.
pub const CACHE_KEY_STATE_VERSION: u32 = 1;

/// A revoked Nix signing/trusted key identifier for a namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyRevocation {
    /// Nix key name / key id (`<name>` from `<name>:<base64>`).
    pub key_name: String,
    /// Optional public key pinned at revocation time (`<name>:<base64>`).
    #[serde(default)]
    pub public_key: Option<String>,
    /// Revocation timestamp.
    pub revoked_at: Timestamp,
    /// Bounded safe reason label.
    pub reason: String,
}

impl CacheKeyRevocation {
    /// Validates fields and optional public key binding.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        validate_key_name(&self.key_name)?;
        if let Some(public_key) = &self.public_key {
            let (name, _) = parse_nix_public_key(public_key)?;
            if name != self.key_name {
                return Err(ArtifactError::InvalidInput(
                    "revocation public_key name does not match key_name".into(),
                ));
            }
        }
        validate_reason(&self.reason)?;
        Ok(())
    }
}

/// Per-namespace key lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyState {
    /// State format version.
    pub version: u32,
    /// Preferred signing key id (always one of `active_keys` when set).
    #[serde(default)]
    pub primary_key: Option<String>,
    /// Keys currently used to sign narinfos, primary first during overlap.
    #[serde(default)]
    pub active_keys: Vec<String>,
    /// Keys retired from signing (still permitted for verification only if
    /// independently trusted; revoked keys are rejected).
    #[serde(default)]
    pub retired_keys: Vec<String>,
    /// Revoked key ids/trusted Nix keys (fail-closed).
    #[serde(default)]
    pub revocations: Vec<CacheKeyRevocation>,
}

impl Default for CacheKeyState {
    fn default() -> Self {
        Self {
            version: CACHE_KEY_STATE_VERSION,
            primary_key: None,
            active_keys: Vec::new(),
            retired_keys: Vec::new(),
            revocations: Vec::new(),
        }
    }
}

impl CacheKeyState {
    /// Validates structure and unique key names.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if self.version != CACHE_KEY_STATE_VERSION {
            return Err(ArtifactError::InvalidInput(format!(
                "unsupported cache key state version {}",
                self.version
            )));
        }
        let mut active = BTreeSet::new();
        for key in &self.active_keys {
            validate_key_name(key)?;
            if !active.insert(key.as_str()) {
                return Err(ArtifactError::InvalidInput(
                    "cache key state contains duplicate active keys".into(),
                ));
            }
        }
        let mut retired = BTreeSet::new();
        for key in &self.retired_keys {
            validate_key_name(key)?;
            if !retired.insert(key.as_str()) {
                return Err(ArtifactError::InvalidInput(
                    "cache key state contains duplicate retired keys".into(),
                ));
            }
            if active.contains(key.as_str()) {
                return Err(ArtifactError::InvalidInput(
                    "cache key cannot be active and retired at once".into(),
                ));
            }
        }
        if let Some(primary) = &self.primary_key {
            validate_key_name(primary)?;
            if !active.contains(primary.as_str()) {
                return Err(ArtifactError::InvalidInput(
                    "cache primary key must be active".into(),
                ));
            }
        }
        let mut revoked = BTreeSet::new();
        for revocation in &self.revocations {
            revocation.validate()?;
            if !revoked.insert(revocation.key_name.as_str()) {
                return Err(ArtifactError::InvalidInput(
                    "cache key state contains duplicate revocations".into(),
                ));
            }
            if active.contains(revocation.key_name.as_str()) {
                return Err(ArtifactError::InvalidInput(
                    "a revoked cache key cannot be active".into(),
                ));
            }
        }
        Ok(())
    }

    /// Active signing key names in deterministic primary-first order.
    pub fn ordered_active_keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.active_keys.len());
        if let Some(primary) = &self.primary_key {
            if self.active_keys.iter().any(|key| key == primary) {
                out.push(primary.clone());
            }
        }
        for key in &self.active_keys {
            if !out.contains(key) {
                out.push(key.clone());
            }
        }
        out
    }

    /// Revoked key names.
    pub fn revoked_key_names(&self) -> BTreeSet<String> {
        self.revocations
            .iter()
            .map(|record| record.key_name.clone())
            .collect()
    }
}

/// One loaded signing key with lifecycle flags (public data only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheSigningKeyRecord {
    /// Key id/name.
    pub key_name: String,
    /// Public key (`<name>:<base64>`).
    pub public_key: String,
    /// Whether this key is in the active signing set.
    #[serde(default)]
    pub active: bool,
    /// Whether this key is the primary signing key.
    #[serde(default)]
    pub primary: bool,
    /// Whether this key was retired from signing.
    #[serde(default)]
    pub retired: bool,
    /// Whether this key is revoked for the namespace.
    #[serde(default)]
    pub revoked: bool,
    /// Whether key material is currently loaded by the signer.
    #[serde(default)]
    pub loaded: bool,
}

/// Operator-facing key/keyring status (no secret material).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeysReport {
    /// Namespace reported.
    pub namespace: crate::cache::model::CacheNamespace,
    /// Whether a generic Nix signer is bound.
    pub signer_available: bool,
    /// Primary signing key id, when set.
    #[serde(default)]
    pub primary_key: Option<String>,
    /// Active signing key ids (primary first).
    #[serde(default)]
    pub active_keys: Vec<String>,
    /// Retired signing key ids.
    #[serde(default)]
    pub retired_keys: Vec<String>,
    /// Revoked key records.
    #[serde(default)]
    pub revoked_keys: Vec<CacheKeyRevocation>,
    /// Loaded keys and lifecycle flags.
    #[serde(default)]
    pub keys: Vec<CacheSigningKeyRecord>,
}

/// Validates a Nix key name/id (`<name>` part of `<name>:<base64>`).
pub fn validate_key_name(name: &str) -> Result<(), ArtifactError> {
    if name.is_empty() || name.len() > 128 {
        return Err(ArtifactError::InvalidInput(
            "cache key id must be 1..=128 characters".into(),
        ));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(ArtifactError::InvalidInput(
            "cache key id contains invalid characters".into(),
        ));
    }
    Ok(())
}

fn validate_reason(reason: &str) -> Result<(), ArtifactError> {
    if reason.is_empty()
        || reason.len() > 128
        || reason.trim() != reason
        || reason
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(ArtifactError::InvalidInput(
            "cache key revocation reason must be a bounded token without whitespace".into(),
        ));
    }
    Ok(())
}

/// Validates that a store path is a Nix derivation store path.
pub fn validate_derivation_path(path: &str) -> Result<(), ArtifactError> {
    validate_nix_store_path(path)?;
    if !path.ends_with(".drv") {
        return Err(ArtifactError::InvalidInput(
            "build-through deriver must be a Nix derivation store path ending in `.drv`".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn public_key() -> String {
        "cache-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string()
    }

    #[test]
    fn key_state_validates_lifecycle_and_revocation() {
        let mut state = CacheKeyState {
            primary_key: Some("old".into()),
            active_keys: vec!["old".into(), "new".into()],
            ..Default::default()
        };
        state.validate().unwrap();
        assert_eq!(state.ordered_active_keys(), vec!["old", "new"]);
        state.primary_key = Some("new".into());
        assert_eq!(state.ordered_active_keys(), vec!["new", "old"]);
        state.primary_key = Some("missing".into());
        assert!(state.validate().is_err());
        let state = CacheKeyState {
            active_keys: vec!["old".into()],
            retired_keys: vec!["old".into()],
            ..Default::default()
        };
        assert!(state.validate().is_err());
        let mut state = CacheKeyState {
            revocations: vec![CacheKeyRevocation {
                key_name: "cache-test-1".into(),
                public_key: Some(public_key()),
                revoked_at: from_unix_secs(10),
                reason: "compromised".into(),
            }],
            ..Default::default()
        };
        state.validate().unwrap();
        assert!(state.revoked_key_names().contains("cache-test-1"));
        state.revocations[0].public_key =
            Some("other-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into());
        assert!(state.validate().is_err());
        assert!(validate_key_name("bad key").is_err());
        assert!(
            validate_derivation_path("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-test").is_err()
        );
        assert!(
            validate_derivation_path("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-test.drv")
                .is_ok()
        );
    }
}
