//! Domain entities for pluggable secrets management (ADR-018).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Open identifier of one secrets management backend.
///
/// Backends are discovered from descriptors (built-ins plus configuration and
/// provider manifests); the domain keeps only the validated identifier and the
/// report shapes, never a closed vendor list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretBackendId(String);

impl SecretBackendId {
    /// The sentinel used when no backend is declared.
    pub fn none() -> Self {
        Self("none".to_string())
    }

    /// Whether this identifier is the no-backend sentinel.
    pub fn is_none(&self) -> bool {
        self.0 == "none"
    }

    /// Parses and validates an open backend identifier.
    pub fn parse(value: &str) -> Result<Self, crate::errors::NodError> {
        if value.is_empty() {
            return Err(crate::errors::NodError::config(
                "secret backend id must not be empty",
            ));
        }
        if value.trim() != value {
            return Err(crate::errors::NodError::config(format!(
                "secret backend id `{value}` must not have leading or trailing whitespace"
            )));
        }
        if value.len() > 128 {
            return Err(crate::errors::NodError::config(format!(
                "secret backend id `{value}` exceeds 128 characters"
            )));
        }
        if value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(crate::errors::NodError::config(format!(
                "secret backend id `{value}` must not contain whitespace or control characters"
            )));
        }
        Ok(Self(value.to_string()))
    }

    /// The identifier text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SecretBackendId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Descriptor for one secrets management backend.
///
/// Detection paths/globs, secret file globs, check/rekey argv templates
/// (`{file}` is replaced by the secret path), inherited environment variable
/// names and backend settings are data, so built-ins and user/provider
/// manifests share one registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretBackendDescriptor {
    /// Backend identifier.
    pub id: SecretBackendId,
    /// Paths/globs (relative to the flake root) whose presence selects this backend.
    #[serde(default)]
    pub detection_paths: Vec<String>,
    /// Secret file globs (relative to the flake root).
    #[serde(default)]
    pub secret_globs: Vec<String>,
    /// Check/decrypt argv template; `{file}` is replaced by the secret path.
    #[serde(default)]
    pub check_command: Vec<String>,
    /// Rekey argv template; `{file}` is replaced by the secret path.
    #[serde(default)]
    pub rekey_command: Vec<String>,
    /// Environment variable names passed to check/rekey commands.
    #[serde(default)]
    pub env: Vec<String>,
    /// Opaque backend settings.
    #[serde(default)]
    pub settings: serde_json::Value,
}

/// Verification status for a single secret item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretStatus {
    /// Secret name or identifier.
    pub name: String,
    /// Path to the encrypted secret file.
    pub path: PathBuf,
    /// Whether the file was successfully decrypted.
    pub decryptable: bool,
    /// Whether the target host's public key is present in recipient rules.
    pub recipient_matched: bool,
    /// Descriptive error message if verification failed.
    pub error: Option<String>,
}

/// Aggregated secret verification report for a single host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretCheckReport {
    /// Target host name.
    pub host_name: String,
    /// Secrets provider in use.
    pub provider: SecretBackendId,
    /// Total number of secrets examined.
    pub secrets_count: usize,
    /// True if all secrets are valid and decryptable.
    pub valid: bool,
    /// Detailed status per secret file.
    pub details: Vec<SecretStatus>,
}

/// Options controlling the secret rekey operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RekeyOptions {
    /// Preview rekey actions without modifying files on disk.
    pub dry_run: bool,
    /// Create `.bak` backup copies before rekeying.
    pub backup: bool,
}

impl Default for RekeyOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            backup: true,
        }
    }
}

/// Outcome of rekeying secrets for a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RekeyReport {
    /// Target host name.
    pub host_name: String,
    /// Secrets provider in use.
    pub provider: SecretBackendId,
    /// List of file paths rekeyed.
    pub files_rekeyed: Vec<PathBuf>,
    /// Whether rekeying succeeded.
    pub ok: bool,
    /// Error message if rekeying failed.
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_report_serializes_and_deserializes() {
        let report = SecretCheckReport {
            host_name: "yorke".to_string(),
            provider: SecretBackendId::parse("sops").unwrap(),
            secrets_count: 1,
            valid: true,
            details: vec![SecretStatus {
                name: "wireguard-key".to_string(),
                path: PathBuf::from("secrets/wireguard.yaml"),
                decryptable: true,
                recipient_matched: true,
                error: None,
            }],
        };

        let json = serde_json::to_string(&report).unwrap();
        let parsed: SecretCheckReport = serde_json::from_str(&json).unwrap();
        assert_eq!(report, parsed);
    }
}
