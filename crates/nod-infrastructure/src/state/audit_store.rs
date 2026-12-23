//! Daemon-private tamper-evident audit store (H4).
//!
//! Entries are appended as JSON lines to `<state-dir>/private/audit.jsonl`
//! (mode `0600`, daemon single writer, mutex + flock, `sync_data`). Each entry
//! is chained by `seq`/`prev_hash`, hashed with SHA-256 over its canonical
//! fields (excluding `hash`/`signature`) and signed with the Ed25519 key in
//! `<state-dir>/private/audit.key` (mode `0600`, generated on first start).
//! The public key is published at `<state-dir>/audit.pub` (mode `0644`) and a
//! signed head anchor at `<state-dir>/private/audit.head` detects tail
//! truncation.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, open_private_lock, private_dir, write_atomic_private,
    write_atomic_public,
};
use nod_domain::audit::{AuditEntry, AuditOperation, AUDIT_ENTRY_VERSION, AUDIT_GENESIS_PREV_HASH};
use nod_domain::errors::NodError;
use nod_domain::event::RunId;
use nod_domain::ports::audit_store::{
    AuditAdminPort, AuditInfo, AuditInvalidEntry, AuditStorePort, AuditVerifyResult,
};
use nod_domain::time::Timestamp;

/// Public key document format version.
pub const AUDIT_PUBLIC_KEY_VERSION: u32 = 1;
/// Maximum bytes accepted for one audit text field.
pub const MAX_AUDIT_TEXT_BYTES: usize = 4096;

/// Public key document written to `<state-dir>/audit.pub`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditPublicKeyFile {
    /// Document format version.
    pub version: u32,
    /// Signature algorithm (`ed25519`).
    pub algorithm: String,
    /// Key identifier included in every signed entry.
    pub key_id: String,
    /// Public key bytes as lowercase hex.
    pub public_key: String,
}

/// Head anchor written after each append to detect tail truncation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuditHead {
    version: u32,
    seq: u64,
    hash: String,
    key_id: String,
    signature: String,
}

/// Canonical entry shape covered by the hash.
#[derive(Debug, Serialize)]
struct CanonicalAuditEntry<'a> {
    version: u32,
    seq: u64,
    prev_hash: &'a str,
    key_id: &'a str,
    at: Timestamp,
    host: &'a str,
    operation: AuditOperation,
    outcome: &'a str,
    revision: Option<&'a str>,
    duration_ms: Option<u64>,
    detail: Option<&'a str>,
    actor: Option<&'a nod_domain::actor::Actor>,
    actor_chain: &'a [nod_domain::trust::Principal],
    correlation_id: Option<&'a str>,
    executor: Option<&'a str>,
    capability: Option<&'a str>,
    plan_hash: Option<&'a str>,
    approval_id: Option<&'a str>,
    run_id: Option<&'a RunId>,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(u8::try_from(high * 16 + low).ok()?);
    }
    Some(out)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn key_id_for(public_key: &VerifyingKey) -> String {
    sha256_hex(&public_key.to_bytes())
}

fn canonical_bytes(
    entry: &AuditEntry,
    version: u32,
    seq: u64,
    prev_hash: &str,
    key_id: &str,
) -> Result<Vec<u8>, NodError> {
    let canonical = CanonicalAuditEntry {
        version,
        seq,
        prev_hash,
        key_id,
        at: entry.at,
        host: &entry.host,
        operation: entry.operation.clone(),
        outcome: &entry.outcome,
        revision: entry.revision.as_deref(),
        duration_ms: entry.duration_ms,
        detail: entry.detail.as_deref(),
        actor: entry.actor.as_ref(),
        actor_chain: &entry.actor_chain,
        correlation_id: entry.correlation_id.as_deref(),
        executor: entry.executor.as_deref(),
        capability: entry.capability.as_deref(),
        plan_hash: entry.plan_hash.as_deref(),
        approval_id: entry.approval_id.as_deref(),
        run_id: entry.run_id.as_ref(),
    };
    serde_json::to_vec(&canonical)
        .map_err(|error| NodError::config(format!("cannot canonicalize audit entry: {error}")))
}

fn validate_entry_sizes(entry: &AuditEntry) -> Result<(), NodError> {
    let checks = [
        ("host", entry.host.len()),
        ("outcome", entry.outcome.len()),
        ("revision", entry.revision.as_deref().map_or(0, str::len)),
        ("detail", entry.detail.as_deref().map_or(0, str::len)),
        (
            "correlation_id",
            entry.correlation_id.as_deref().map_or(0, str::len),
        ),
        ("executor", entry.executor.as_deref().map_or(0, str::len)),
        (
            "capability",
            entry.capability.as_deref().map_or(0, str::len),
        ),
        ("plan_hash", entry.plan_hash.as_deref().map_or(0, str::len)),
        (
            "approval_id",
            entry.approval_id.as_deref().map_or(0, str::len),
        ),
        (
            "run_id",
            entry.run_id.as_ref().map_or(0, |run| run.as_str().len()),
        ),
    ];
    for (field, length) in checks {
        if length > MAX_AUDIT_TEXT_BYTES {
            return Err(NodError::config(format!(
                "audit field '{field}' exceeds {MAX_AUDIT_TEXT_BYTES} bytes"
            )));
        }
    }
    Ok(())
}

fn public_key_document(verifying_key: &VerifyingKey, key_id: &str) -> AuditPublicKeyFile {
    AuditPublicKeyFile {
        version: AUDIT_PUBLIC_KEY_VERSION,
        algorithm: "ed25519".to_string(),
        key_id: key_id.to_string(),
        public_key: hex_encode(&verifying_key.to_bytes()),
    }
}

/// Daemon-private signed audit store.
pub struct PrivateAuditStore {
    path: PathBuf,
    key_path: PathBuf,
    public_path: PathBuf,
    head_path: PathBuf,
    lock_path: PathBuf,
    signing_key: SigningKey,
    verifying_key: VerifyingKey,
    key_id: String,
    lock: Mutex<()>,
}

impl std::fmt::Debug for PrivateAuditStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivateAuditStore")
            .field("path", &self.path)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl PrivateAuditStore {
    /// Opens the store, creating the signing key and public key file on first
    /// start.
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, NodError> {
        let base = state_dir.as_ref().to_path_buf();
        ensure_state_layout(&base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state layout {}: {error}",
                base.display()
            ))
        })?;
        let private = private_dir(&base);
        ensure_private_dir(&private).map_err(|error| {
            NodError::config(format!(
                "cannot create private state dir {}: {error}",
                private.display()
            ))
        })?;
        let key_path = private.join("audit.key");
        let signing_key = if key_path.exists() {
            let raw = fs::read(&key_path).map_err(|error| {
                NodError::config(format!(
                    "cannot read audit key {}: {error}",
                    key_path.display()
                ))
            })?;
            let bytes: [u8; 32] = raw.try_into().map_err(|_| {
                NodError::config(format!(
                    "invalid audit key {}: expected 32 bytes",
                    key_path.display()
                ))
            })?;
            SigningKey::from_bytes(&bytes)
        } else {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).map_err(|error| {
                NodError::config(format!("cannot generate audit signing key: {error}"))
            })?;
            write_atomic_private(&key_path, &bytes).map_err(|error| {
                NodError::config(format!(
                    "cannot write audit key {}: {error}",
                    key_path.display()
                ))
            })?;
            SigningKey::from_bytes(&bytes)
        };
        let verifying_key = signing_key.verifying_key();
        let key_id = key_id_for(&verifying_key);
        let public_path = base.join("audit.pub");
        let public_document = public_key_document(&verifying_key, &key_id);
        let public_raw = serde_json::to_vec_pretty(&public_document).map_err(|error| {
            NodError::config(format!("cannot serialize audit public key: {error}"))
        })?;
        write_atomic_public(&public_path, &public_raw).map_err(|error| {
            NodError::config(format!(
                "cannot write audit public key {}: {error}",
                public_path.display()
            ))
        })?;
        let path = private.join("audit.jsonl");
        let head_path = private.join("audit.head");
        let lock_path = private.join("audit.lock");
        Ok(Self {
            path,
            key_path,
            public_path,
            head_path,
            lock_path,
            signing_key,
            verifying_key,
            key_id,
            lock: Mutex::new(()),
        })
    }

    /// The audit log path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The private signing key path.
    pub fn key_path(&self) -> &Path {
        &self.key_path
    }

    /// The public key file path.
    pub fn public_path(&self) -> &Path {
        &self.public_path
    }

    /// The public signing key id.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    fn read_entries(&self) -> Result<Vec<AuditEntry>, NodError> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.path).map_err(|error| {
            NodError::config(format!(
                "cannot read audit log {}: {error}",
                self.path.display()
            ))
        })?;
        let mut entries = Vec::new();
        for (line_number, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let entry: AuditEntry = serde_json::from_str(line).map_err(|error| {
                NodError::config(format!(
                    "corrupt audit log {} line {}: {error}",
                    self.path.display(),
                    line_number + 1
                ))
            })?;
            entries.push(entry);
        }
        Ok(entries)
    }

    fn head_for(&self, entry: &AuditEntry) -> Result<AuditHead, NodError> {
        let hash = entry
            .hash
            .clone()
            .ok_or_else(|| NodError::config("signed audit entry is missing its hash"))?;
        let hash_bytes = hex_decode(&hash)
            .ok_or_else(|| NodError::config("signed audit entry hash is not hex"))?;
        let signature = self.signing_key.sign(&hash_bytes);
        Ok(AuditHead {
            version: AUDIT_ENTRY_VERSION,
            seq: entry.seq.unwrap_or_default(),
            hash,
            key_id: self.key_id.clone(),
            signature: hex_encode(&signature.to_bytes()),
        })
    }

    fn write_head(&self, entry: &AuditEntry) -> Result<(), NodError> {
        let head = self.head_for(entry)?;
        let raw = serde_json::to_vec_pretty(&head)
            .map_err(|error| NodError::config(format!("cannot serialize audit head: {error}")))?;
        write_atomic_private(&self.head_path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write audit head {}: {error}",
                self.head_path.display()
            ))
        })
    }

    fn read_head(&self) -> Result<Option<AuditHead>, NodError> {
        if !self.head_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&self.head_path).map_err(|error| {
            NodError::config(format!(
                "cannot read audit head {}: {error}",
                self.head_path.display()
            ))
        })?;
        let head: AuditHead = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "corrupt audit head {}: {error}",
                self.head_path.display()
            ))
        })?;
        Ok(Some(head))
    }

    fn append_entry(&self, mut entry: AuditEntry) -> Result<AuditEntry, NodError> {
        validate_entry_sizes(&entry)?;
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _lock_file = open_private_lock(&self.lock_path)
            .map_err(|error| {
                NodError::config(format!(
                    "cannot open audit lock {}: {error}",
                    self.lock_path.display()
                ))
            })
            .and_then(|file| {
                let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if result != 0 {
                    Err(NodError::config(format!(
                        "cannot lock audit log {}: {}",
                        self.path.display(),
                        std::io::Error::last_os_error()
                    )))
                } else {
                    Ok(file)
                }
            })?;
        let existing = self.read_entries()?;
        let (seq, prev_hash) = match existing.last() {
            Some(last) => {
                let seq = last
                    .seq
                    .ok_or_else(|| NodError::config("audit log has an unsigned entry"))?;
                let hash = last
                    .hash
                    .clone()
                    .ok_or_else(|| NodError::config("audit log entry is missing its hash"))?;
                (seq + 1, hash)
            }
            None => (1, AUDIT_GENESIS_PREV_HASH.to_string()),
        };
        let canonical =
            canonical_bytes(&entry, AUDIT_ENTRY_VERSION, seq, &prev_hash, &self.key_id)?;
        let hash = sha256_hex(&canonical);
        let hash_bytes =
            hex_decode(&hash).ok_or_else(|| NodError::config("computed audit hash is not hex"))?;
        let signature = self.signing_key.sign(&hash_bytes);
        entry.version = Some(AUDIT_ENTRY_VERSION);
        entry.seq = Some(seq);
        entry.prev_hash = Some(prev_hash);
        entry.hash = Some(hash);
        entry.signature = Some(hex_encode(&signature.to_bytes()));
        entry.key_id = Some(self.key_id.clone());

        let mut line = serde_json::to_string(&entry)
            .map_err(|error| NodError::config(format!("cannot serialize audit entry: {error}")))?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|error| {
                NodError::config(format!(
                    "cannot open audit log {}: {error}",
                    self.path.display()
                ))
            })?;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        file.write_all(line.as_bytes()).map_err(|error| {
            NodError::config(format!(
                "cannot append audit log {}: {error}",
                self.path.display()
            ))
        })?;
        file.flush().map_err(|error| {
            NodError::config(format!(
                "cannot flush audit log {}: {error}",
                self.path.display()
            ))
        })?;
        let _ = file.sync_data();
        self.write_head(&entry)?;
        Ok(entry)
    }

    /// Verifies all entries, the chain and the head anchor.
    pub fn verify_entries(&self) -> Result<AuditVerifyResult, NodError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let raw = if self.path.exists() {
            fs::read_to_string(&self.path).map_err(|error| {
                NodError::config(format!(
                    "cannot read audit log {}: {error}",
                    self.path.display()
                ))
            })?
        } else {
            String::new()
        };
        let lines: Vec<&str> = raw.lines().filter(|line| !line.trim().is_empty()).collect();
        let total = lines.len() as u64;
        let mut expected_prev = AUDIT_GENESIS_PREV_HASH.to_string();
        let mut last_entry: Option<AuditEntry> = None;
        for (expected_seq, (index, line)) in (1_u64..).zip(lines.iter().enumerate()) {
            let entry: AuditEntry = match serde_json::from_str(line) {
                Ok(entry) => entry,
                Err(_) => {
                    return Ok(AuditVerifyResult {
                        valid: false,
                        entries: total,
                        first_invalid: Some(AuditInvalidEntry {
                            index: index as u64,
                            seq: None,
                            reason: "corrupt_entry".to_string(),
                        }),
                    })
                }
            };
            let seq = match entry.seq {
                Some(seq) => seq,
                None => {
                    return Ok(AuditVerifyResult {
                        valid: false,
                        entries: total,
                        first_invalid: Some(AuditInvalidEntry {
                            index: index as u64,
                            seq: None,
                            reason: "missing_signed_fields".to_string(),
                        }),
                    })
                }
            };
            if entry.version != Some(AUDIT_ENTRY_VERSION) {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: "unsupported_version".to_string(),
                    }),
                });
            }
            if seq != expected_seq {
                let reason = if seq < expected_seq {
                    "reordered_or_duplicate"
                } else {
                    "sequence_gap"
                };
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: reason.to_string(),
                    }),
                });
            }
            if entry.prev_hash.as_deref() != Some(expected_prev.as_str()) {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: "prev_hash_mismatch".to_string(),
                    }),
                });
            }
            if entry.key_id.as_deref() != Some(self.key_id.as_str()) {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: "key_id_mismatch".to_string(),
                    }),
                });
            }
            let canonical = canonical_bytes(
                &entry,
                AUDIT_ENTRY_VERSION,
                seq,
                &expected_prev,
                &self.key_id,
            )?;
            let computed = sha256_hex(&canonical);
            if entry.hash.as_deref() != Some(computed.as_str()) {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: "hash_mismatch".to_string(),
                    }),
                });
            }
            let signature_bytes = entry
                .signature
                .as_deref()
                .and_then(hex_decode)
                .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok());
            let Some(signature_bytes) = signature_bytes else {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: "signature_invalid".to_string(),
                    }),
                });
            };
            let signature = Signature::from_bytes(&signature_bytes);
            let hash_bytes = hex_decode(&computed).unwrap_or_default();
            if self.verifying_key.verify(&hash_bytes, &signature).is_err() {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: index as u64,
                        seq: Some(seq),
                        reason: "signature_invalid".to_string(),
                    }),
                });
            }
            expected_prev = computed;
            last_entry = Some(entry);
        }

        // A signed head anchor detects tail truncation.
        match (last_entry.as_ref(), self.read_head()?) {
            (None, None) => {}
            (Some(entry), Some(head)) => {
                let Some(hash_bytes) = hex_decode(&head.hash) else {
                    return Ok(AuditVerifyResult {
                        valid: false,
                        entries: total,
                        first_invalid: Some(AuditInvalidEntry {
                            index: total.saturating_sub(1),
                            seq: entry.seq,
                            reason: "head_invalid".to_string(),
                        }),
                    });
                };
                let signature_bytes =
                    hex_decode(&head.signature).and_then(|bytes| <[u8; 64]>::try_from(bytes).ok());
                let Some(signature_bytes) = signature_bytes else {
                    return Ok(AuditVerifyResult {
                        valid: false,
                        entries: total,
                        first_invalid: Some(AuditInvalidEntry {
                            index: total.saturating_sub(1),
                            seq: entry.seq,
                            reason: "head_invalid".to_string(),
                        }),
                    });
                };
                let signature = Signature::from_bytes(&signature_bytes);
                if head.key_id != self.key_id
                    || self.verifying_key.verify(&hash_bytes, &signature).is_err()
                {
                    return Ok(AuditVerifyResult {
                        valid: false,
                        entries: total,
                        first_invalid: Some(AuditInvalidEntry {
                            index: total.saturating_sub(1),
                            seq: entry.seq,
                            reason: "head_invalid".to_string(),
                        }),
                    });
                }
                if head.seq != entry.seq.unwrap_or_default()
                    || head.hash != entry.hash.clone().unwrap_or_default()
                {
                    let reason = if head.seq > entry.seq.unwrap_or_default() {
                        "truncated"
                    } else {
                        "head_mismatch"
                    };
                    return Ok(AuditVerifyResult {
                        valid: false,
                        entries: total,
                        first_invalid: Some(AuditInvalidEntry {
                            index: total.saturating_sub(1),
                            seq: entry.seq,
                            reason: reason.to_string(),
                        }),
                    });
                }
            }
            (Some(entry), None) => {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: total,
                    first_invalid: Some(AuditInvalidEntry {
                        index: total.saturating_sub(1),
                        seq: entry.seq,
                        reason: "missing_head".to_string(),
                    }),
                })
            }
            (None, Some(_)) => {
                return Ok(AuditVerifyResult {
                    valid: false,
                    entries: 0,
                    first_invalid: Some(AuditInvalidEntry {
                        index: 0,
                        seq: None,
                        reason: "truncated".to_string(),
                    }),
                })
            }
        }
        Ok(AuditVerifyResult {
            valid: true,
            entries: total,
            first_invalid: None,
        })
    }

    /// Public key info.
    pub fn key_info(&self) -> AuditInfo {
        AuditInfo {
            algorithm: "ed25519".to_string(),
            key_id: self.key_id.clone(),
            public_key: hex_encode(&self.verifying_key.to_bytes()),
            public_key_path: self.public_path.display().to_string(),
        }
    }
}

/// Lazily-opened private audit store for embedded CLI mode.
///
/// Uses the same `<state-dir>/private/audit.jsonl` layout and signing key as
/// the daemon, but opens it only when an operation actually records or reads
/// audit entries. Read-only commands therefore never create state.
pub struct LocalAuditStore {
    base: PathBuf,
    inner: Mutex<Option<Arc<PrivateAuditStore>>>,
}

impl LocalAuditStore {
    /// Builds a lazy store rooted at `state_dir`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            base: state_dir.as_ref().to_path_buf(),
            inner: Mutex::new(None),
        }
    }

    /// The signed audit log path.
    pub fn path(&self) -> PathBuf {
        private_dir(&self.base).join("audit.jsonl")
    }

    fn open(&self) -> Result<Arc<PrivateAuditStore>, NodError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(store) = guard.as_ref() {
            return Ok(store.clone());
        }
        let store = Arc::new(PrivateAuditStore::open(&self.base)?);
        *guard = Some(store.clone());
        Ok(store)
    }
}

#[async_trait]
impl AuditStorePort for LocalAuditStore {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.open()?.record(entry).await
    }

    async fn entries(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        if !self.path().exists() {
            return Ok(Vec::new());
        }
        self.open()?.entries(host, limit).await
    }

    async fn preflight(&self) -> Result<(), NodError> {
        self.open().map(|_| ())
    }

    fn location(&self) -> Option<PathBuf> {
        Some(self.path())
    }
}

#[async_trait]
impl AuditStorePort for PrivateAuditStore {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.append_entry(entry).map(|_| ())
    }

    async fn entries(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        let mut all = self.read_entries()?;
        if let Some(host_filter) = &host {
            all.retain(|entry| &entry.host == host_filter);
        }
        all.reverse();
        if let Some(limit) = limit {
            all.truncate(limit);
        }
        Ok(all)
    }

    fn location(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }
}

#[async_trait]
impl AuditAdminPort for PrivateAuditStore {
    async fn record_signed(&self, entry: AuditEntry) -> Result<AuditEntry, NodError> {
        self.append_entry(entry)
    }

    async fn list(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        AuditStorePort::entries(self, host, limit).await
    }

    async fn verify(&self) -> Result<AuditVerifyResult, NodError> {
        self.verify_entries()
    }

    async fn info(&self) -> Result<AuditInfo, NodError> {
        Ok(self.key_info())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::actor::Actor;
    use nod_domain::time::from_unix_secs;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn entry(host: &str, secs: u64) -> AuditEntry {
        AuditEntry::at(
            from_unix_secs(secs),
            host,
            AuditOperation::deploy(),
            "completed",
        )
        .with_actor(Some(Actor {
            uid: 1000,
            user: "alice".into(),
            groups: vec!["ops".into()],
            agent: Some("ci".into()),
        }))
    }

    #[test]
    fn keys_and_entries_are_private_and_public_key_is_published() {
        let dir = tempdir().unwrap();
        let store = PrivateAuditStore::open(dir.path()).unwrap();
        let signed = store.append_entry(entry("atlas", 1)).unwrap();
        assert_eq!(signed.version, Some(AUDIT_ENTRY_VERSION));
        assert_eq!(signed.seq, Some(1));
        assert_eq!(signed.prev_hash.as_deref(), Some(AUDIT_GENESIS_PREV_HASH));
        assert!(signed.hash.is_some());
        assert!(signed.signature.is_some());
        assert_eq!(signed.key_id.as_deref(), Some(store.key_id()));

        assert_eq!(
            fs::metadata(store.key_path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(store.public_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(private_dir(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        let public: AuditPublicKeyFile =
            serde_json::from_str(&fs::read_to_string(store.public_path()).unwrap()).unwrap();
        assert_eq!(public.key_id, store.key_id());
        assert_eq!(public.algorithm, "ed25519");
    }

    #[test]
    fn chain_verifies_and_signature_and_hash_cover_fields() {
        let dir = tempdir().unwrap();
        let store = PrivateAuditStore::open(dir.path()).unwrap();
        let first = store.append_entry(entry("atlas", 1)).unwrap();
        let second = store.append_entry(entry("boreas", 2)).unwrap();
        assert_eq!(second.seq, Some(2));
        assert_eq!(second.prev_hash, first.hash);
        let verified = store.verify_entries().unwrap();
        assert!(verified.valid);
        assert_eq!(verified.entries, 2);
        assert!(verified.first_invalid.is_none());

        // Changing any covered field invalidates the hash.
        let mut tampered = first.clone();
        tampered.outcome = "failed".to_string();
        let canonical = canonical_bytes(
            &tampered,
            AUDIT_ENTRY_VERSION,
            1,
            AUDIT_GENESIS_PREV_HASH,
            store.key_id(),
        )
        .unwrap();
        assert_ne!(sha256_hex(&canonical), first.hash.clone().unwrap());
    }

    #[test]
    fn tamper_detection_covers_modified_reordered_deleted_truncated_and_forged() {
        let dir = tempdir().unwrap();
        let store = PrivateAuditStore::open(dir.path()).unwrap();
        for index in 1..=3 {
            store
                .append_entry(entry(&format!("host{index}"), index))
                .unwrap();
        }
        assert!(store.verify_entries().unwrap().valid);
        let original = fs::read_to_string(store.path()).unwrap();
        let lines: Vec<&str> = original.lines().collect();
        assert_eq!(lines.len(), 3);

        // Modified field.
        let modified = lines
            .iter()
            .map(|line| {
                if line.contains("host2") {
                    line.replace("host2", "hostX")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(store.path(), modified).unwrap();
        let result = store.verify_entries().unwrap();
        assert!(!result.valid);
        assert_eq!(result.first_invalid.unwrap().reason, "hash_mismatch");

        // Reordered entries.
        fs::write(
            store.path(),
            format!("{}\n{}\n{}\n", lines[1], lines[0], lines[2]),
        )
        .unwrap();
        let result = store.verify_entries().unwrap();
        assert!(!result.valid);
        assert_eq!(result.first_invalid.unwrap().reason, "sequence_gap");

        // Deleted middle entry.
        fs::write(store.path(), format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        let result = store.verify_entries().unwrap();
        assert!(!result.valid);
        assert_eq!(result.first_invalid.unwrap().reason, "sequence_gap");

        // Truncated last entry (head anchor detects the tail removal).
        fs::write(store.path(), format!("{}\n{}\n", lines[0], lines[1])).unwrap();
        let result = store.verify_entries().unwrap();
        assert!(!result.valid);
        assert_eq!(result.first_invalid.unwrap().reason, "truncated");

        // Forged signature.
        fs::write(store.path(), original.clone()).unwrap();
        let forged = lines
            .iter()
            .map(|line| {
                if line.contains("host1") {
                    let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
                    value["signature"] = serde_json::Value::String("00".repeat(64));
                    serde_json::to_string(&value).unwrap()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(store.path(), forged).unwrap();
        let result = store.verify_entries().unwrap();
        assert!(!result.valid);
        assert_eq!(result.first_invalid.unwrap().reason, "signature_invalid");
    }

    #[test]
    fn concurrent_appends_are_serialized_and_keep_a_valid_chain() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(PrivateAuditStore::open(dir.path()).unwrap());
        let mut handles = Vec::new();
        for index in 0..16 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store.append_entry(entry(&format!("host{index}"), index + 1))
            }));
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        let entries = store.read_entries().unwrap();
        assert_eq!(entries.len(), 16);
        let seqs: Vec<u64> = entries.iter().map(|entry| entry.seq.unwrap()).collect();
        assert_eq!(seqs, (1..=16).collect::<Vec<_>>());
        let verified = store.verify_entries().unwrap();
        assert!(verified.valid, "{verified:?}");
        assert_eq!(verified.entries, 16);
    }

    #[test]
    fn agent_actor_and_run_id_are_included_in_signed_entry() {
        let dir = tempdir().unwrap();
        let store = PrivateAuditStore::open(dir.path()).unwrap();
        let mut input = entry("atlas", 1);
        input.run_id = Some(RunId("run-1".to_string()));
        let signed = store.append_entry(input).unwrap();
        let json = serde_json::to_string(&signed).unwrap();
        assert!(json.contains("\"agent\":\"ci\""), "{json}");
        assert!(json.contains("\"run_id\":\"run-1\""), "{json}");
        assert!(json.contains("\"signature\""), "{json}");
        let verified = store.verify_entries().unwrap();
        assert!(verified.valid);
    }
}
