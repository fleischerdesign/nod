//! Audit store port: persistence of per-host deployment outcomes and the
//! tamper-evident daemon audit log (H4).

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::audit::AuditEntry;
use crate::domain::errors::NodError;

/// First invalid entry found while verifying a signed audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditInvalidEntry {
    /// Zero-based entry index in the log.
    pub index: u64,
    /// Sequence number, when the entry could be parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Stable reason slug (for example `hash_mismatch`, `signature_invalid`).
    pub reason: String,
}

/// Result of verifying the signed daemon audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditVerifyResult {
    /// Whether every entry, sequence, hash link and signature is valid.
    pub valid: bool,
    /// Number of entries checked.
    pub entries: u64,
    /// First invalid entry, when verification failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_invalid: Option<AuditInvalidEntry>,
}

/// Public signing-key information exposed by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditInfo {
    /// Signature algorithm (`ed25519`).
    pub algorithm: String,
    /// Key identifier included in every signed entry.
    pub key_id: String,
    /// Public key bytes as lowercase hex.
    pub public_key: String,
    /// Path of the public key file in the state directory.
    pub public_key_path: String,
}

/// Persists operation outcomes for auditability and rollback recovery.
#[async_trait]
pub trait AuditStorePort: Send + Sync {
    /// Records one already-built entry.
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError>;

    /// Reads back the audit history. `host` narrows to a single host and
    /// `limit` caps the count to the newest entries; both are optional (a
    /// missing backing file reads as an empty history, not an error).
    async fn entries(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError>;

    /// Verifies that the backing audit store is available before a
    /// destructive mutation. Legacy standalone stores always succeed; the
    /// daemon-backed store checks daemon availability (and strict mode).
    async fn preflight(&self) -> Result<(), NodError> {
        Ok(())
    }

    /// Where this store keeps its history, when it has a single location.
    ///
    /// An empty answer means "no deployment matched", which is not the same
    /// as "no deployment happened": the reconciler writes as its service
    /// account, so an operator reads a different file unless the location is
    /// shared. `nod audit` names the file it read so the two cannot be
    /// confused.
    fn location(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// Daemon-side signed audit administration (record with chain/signature,
/// list, verify and key info).
#[async_trait]
pub trait AuditAdminPort: Send + Sync + std::fmt::Debug {
    /// Appends one entry, assigning sequence, hashes and signature.
    async fn record_signed(&self, entry: AuditEntry) -> Result<AuditEntry, NodError>;

    /// Lists entries newest-first with optional host filter and limit.
    async fn list(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError>;

    /// Verifies sequence, hash chain and signatures.
    async fn verify(&self) -> Result<AuditVerifyResult, NodError>;

    /// Returns public signing-key information.
    async fn info(&self) -> Result<AuditInfo, NodError>;
}
