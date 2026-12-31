//! File-backed node identity, trust state and operation journal adapters.
//!
//! All private state is written atomically with mode 0600 through the shared
//! state helpers. Key material is never logged or included in errors.

use std::fs;
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nod_domain::enrollment::{EnrollmentError, EnrollmentTokenV1};
use nod_domain::errors::NodError;
use nod_domain::idempotency::OperationJournal;
use nod_domain::identity::{EnrollmentToken, IdentityState, NodeId, NodeKeypair, RevocationList};
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::identity::{IdentityStateStorePort, NodeKeyStorePort, OperationJournalPort};

use crate::crypto::generate_node_keypair;
use crate::state::shared::write_atomic_private;

/// File-backed node key store (`<state>/private/node.key`, mode 0600).
#[derive(Debug, Clone)]
pub struct FileNodeKeyStore {
    path: PathBuf,
}

impl FileNodeKeyStore {
    /// Creates a key store at an explicit path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Creates a key store at `<state_dir>/private/node.key`.
    pub fn for_state(state_dir: &Path) -> Self {
        Self::new(state_dir.join("private").join("node.key"))
    }

    /// Path of the private key file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_existing(&self) -> Result<Option<NodeKeypair>, NodError> {
        self.read_existing_impl(false)
    }

    /// Loads the key for a local CLI client, treating an unreadable private
    /// key as absent so local daemon observation commands can still run as an
    /// unprivileged operator. Corrupt or insecure keys remain hard errors.
    pub fn load_for_cli(&self) -> Result<Option<NodeKeypair>, NodError> {
        self.read_existing_impl(true)
    }

    fn read_existing_impl(
        &self,
        allow_permission_denied: bool,
    ) -> Result<Option<NodeKeypair>, NodError> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error)
                if allow_permission_denied
                    && error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                return Ok(None)
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot inspect node key {}: {error}",
                    self.path.display()
                )))
            }
        };
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(NodError::config(format!(
                "node key {} must be a regular file, not a symlink or directory",
                self.path.display()
            )));
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(NodError::config(format!(
                "node key {} has insecure permissions {mode:o}; expected 0600",
                self.path.display()
            )));
        }
        let raw = match fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error)
                if allow_permission_denied
                    && error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                return Ok(None)
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read node key {}: {error}",
                    self.path.display()
                )))
            }
        };
        let bytes: [u8; 32] = raw.try_into().map_err(|_| {
            NodError::config(format!(
                "invalid node key {}: expected 32 bytes",
                self.path.display()
            ))
        })?;
        Ok(Some(NodeKeypair::from_secret_bytes(bytes)))
    }
}

impl NodeKeyStorePort for FileNodeKeyStore {
    fn load_or_generate(&self) -> Result<NodeKeypair, NodError> {
        if let Some(keypair) = self.load()? {
            return Ok(keypair);
        }
        let keypair = generate_node_keypair()?;
        self.store_atomic(&keypair)?;
        Ok(keypair)
    }

    fn load(&self) -> Result<Option<NodeKeypair>, NodError> {
        self.read_existing()
    }

    fn store_atomic(&self, keypair: &NodeKeypair) -> Result<(), NodError> {
        write_atomic_private(&self.path, &keypair.secret_bytes_for_store()).map_err(|error| {
            NodError::config(format!(
                "cannot write node key {}: {error}",
                self.path.display()
            ))
        })
    }
}

/// File-backed identity state store (`<state>/private/identity-state.json`).
#[derive(Debug, Clone)]
pub struct FileIdentityStateStore {
    path: PathBuf,
}

impl FileIdentityStateStore {
    /// Creates a state store at an explicit path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Creates a state store at `<state_dir>/private/identity-state.json`.
    pub fn for_state(state_dir: &Path) -> Self {
        Self::new(state_dir.join("private").join("identity-state.json"))
    }

    /// Path of the persisted state file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl IdentityStateStorePort for FileIdentityStateStore {
    fn load(&self) -> Result<IdentityState, NodError> {
        let raw = match fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(IdentityState::default())
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read identity state {}: {error}",
                    self.path.display()
                )))
            }
        };
        serde_json::from_slice(&raw).map_err(|error| {
            NodError::config(format!(
                "invalid identity state {}: {error}",
                self.path.display()
            ))
        })
    }

    fn save(&self, state: &IdentityState) -> Result<(), NodError> {
        let raw = serde_json::to_vec_pretty(state).map_err(|error| {
            NodError::config(format!("cannot serialize identity state: {error}"))
        })?;
        write_atomic_private(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write identity state {}: {error}",
                self.path.display()
            ))
        })
    }
}

/// File-backed operation journal store (`<state>/private/operation-journal.json`).
#[derive(Debug, Clone)]
pub struct FileOperationJournalStore {
    path: PathBuf,
}

impl FileOperationJournalStore {
    /// Creates a journal store at an explicit path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Creates a journal store at `<state_dir>/private/operation-journal.json`.
    pub fn for_state(state_dir: &Path) -> Self {
        Self::new(state_dir.join("private").join("operation-journal.json"))
    }

    /// Path of the persisted journal file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl OperationJournalPort for FileOperationJournalStore {
    fn load(&self) -> Result<OperationJournal, NodError> {
        let raw = match fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(OperationJournal::default())
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read operation journal {}: {error}",
                    self.path.display()
                )))
            }
        };
        serde_json::from_slice(&raw).map_err(|error| {
            NodError::config(format!(
                "invalid operation journal {}: {error}",
                self.path.display()
            ))
        })
    }

    fn save(&self, journal: &OperationJournal) -> Result<(), NodError> {
        let raw = serde_json::to_vec_pretty(journal).map_err(|error| {
            NodError::config(format!("cannot serialize operation journal: {error}"))
        })?;
        write_atomic_private(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write operation journal {}: {error}",
                self.path.display()
            ))
        })
    }
}

/// Maximum enrollment token file size (16 KiB).
pub const MAX_ENROLLMENT_TOKEN_FILE_BYTES: usize = 16 * 1024;

fn token_load_error(category: &str) -> NodError {
    NodError::config(format!("enrollment token load error: {category}"))
}

fn read_token_file_bytes(path: &Path) -> Result<Vec<u8>, NodError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| token_load_error("io"))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(token_load_error("schema"));
    }
    if metadata.len() > MAX_ENROLLMENT_TOKEN_FILE_BYTES as u64 {
        return Err(token_load_error("schema"));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| token_load_error("io"))?;
    let opened = file.metadata().map_err(|_| token_load_error("io"))?;
    if !opened.file_type().is_file() {
        return Err(token_load_error("schema"));
    }
    let mut bytes = Vec::new();
    file.take((MAX_ENROLLMENT_TOKEN_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| token_load_error("io"))?;
    if bytes.len() > MAX_ENROLLMENT_TOKEN_FILE_BYTES {
        return Err(token_load_error("schema"));
    }
    Ok(bytes)
}

fn parse_token_json(bytes: &[u8]) -> Result<serde_json::Value, NodError> {
    serde_json::from_slice(bytes).map_err(|_| token_load_error("json"))
}

/// Loads an out-of-band legacy enrollment token file (local enrollment path).
pub fn load_enrollment_token(path: &Path) -> Result<EnrollmentToken, NodError> {
    let bytes = read_token_file_bytes(path)?;
    let value = parse_token_json(&bytes)?;
    if value.get("schema_version").is_some() {
        return Err(NodError::config(
            "enrollment token uses schema version 1; set enrollment.remote = true for remote enrollment",
        ));
    }
    let token: EnrollmentToken =
        serde_json::from_value(value).map_err(|_| token_load_error("schema"))?;
    token
        .validate_fields()
        .map_err(|_| token_load_error("schema"))?;
    Ok(token)
}

/// Loads a schema-version-1 remote enrollment token file (remote path).
pub fn load_remote_enrollment_token(path: &Path) -> Result<EnrollmentTokenV1, NodError> {
    let bytes = read_token_file_bytes(path)?;
    let value = parse_token_json(&bytes)?;
    match value.get("schema_version") {
        None => return Err(NodError::enrollment(EnrollmentError::InvalidToken)),
        Some(version) if version.as_u64() == Some(1) => {}
        Some(_) => return Err(token_load_error("schema")),
    }
    let token: EnrollmentTokenV1 =
        serde_json::from_value(value).map_err(|_| token_load_error("schema"))?;
    token
        .validate_fields()
        .map_err(|_| NodError::enrollment(EnrollmentError::InvalidToken))?;
    Ok(token)
}

/// Loads a signed revocation list document from `path`.
pub fn load_revocation_list(path: &Path) -> Result<RevocationList, NodError> {
    let raw = fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read revocation list {}: {error}",
            path.display()
        ))
    })?;
    serde_json::from_str(&raw).map_err(|error| {
        NodError::config(format!(
            "invalid revocation list {}: {error}",
            path.display()
        ))
    })
}

/// Loads or generates the node identity when the node config enables it.
///
/// Identity is enabled when `identity.key_path` or `identity.node_id` is set.
/// A pinned node id without a matching key file is an error (no silent key
/// replacement); a missing key with no pin generates a fresh key atomically.
pub fn load_or_generate_node_identity(
    config: &NodeConfig,
) -> Result<Option<NodeKeypair>, NodError> {
    if !config.identity_enabled() {
        return Ok(None);
    }
    let pinned: Option<NodeId> = config.pinned_node_id()?;
    let path = config
        .identity
        .key_path
        .clone()
        .unwrap_or_else(|| config.state.root.join("private").join("node.key"));
    let store = FileNodeKeyStore::new(path);
    let keypair = match store.load()? {
        Some(keypair) => keypair,
        None => {
            if pinned.is_some() {
                return Err(NodError::auth(format!(
                    "identity.node_id is pinned but no node key exists at {}",
                    store.path().display()
                )));
            }
            let keypair = generate_node_keypair()?;
            store.store_atomic(&keypair)?;
            keypair
        }
    };
    if let Some(pinned) = pinned {
        if keypair.node_id() != pinned {
            return Err(NodError::auth(format!(
                "node key {} does not match pinned identity.node_id",
                store.path().display()
            )));
        }
    }
    Ok(Some(keypair))
}

/// Loads the node identity for a local CLI client. A configured key that is
/// unreadable because it lives in another user's private state is treated as
/// absent; the CLI then uses an ephemeral key for local-only work. Pinned
/// identities without a key still fail closed.
pub fn load_node_identity_for_cli(config: &NodeConfig) -> Result<Option<NodeKeypair>, NodError> {
    if !config.identity_enabled() {
        return Ok(None);
    }
    let pinned = config.pinned_node_id()?;
    let path = config
        .identity
        .key_path
        .clone()
        .unwrap_or_else(|| config.state.root.join("private").join("node.key"));
    let store = FileNodeKeyStore::new(path);
    let keypair = match store.load_for_cli()? {
        Some(keypair) => keypair,
        None => {
            if pinned.is_some() {
                return Err(NodError::auth(format!(
                    "identity.node_id is pinned but no readable node key exists at {}",
                    store.path().display()
                )));
            }
            return Ok(None);
        }
    };
    if let Some(pinned) = pinned {
        if keypair.node_id() != pinned {
            return Err(NodError::auth(format!(
                "node key {} does not match pinned identity.node_id",
                store.path().display()
            )));
        }
    }
    Ok(Some(keypair))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::time::from_unix_secs;

    #[test]
    fn key_store_generates_persists_with_0600_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileNodeKeyStore::for_state(dir.path());
        let key = store.load_or_generate().unwrap();
        assert_eq!(store.path().file_name().unwrap(), "node.key");
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let again = store.load_or_generate().unwrap();
        assert_eq!(key.node_id(), again.node_id());
        assert_eq!(store.load().unwrap().unwrap().node_id(), key.node_id());
    }

    #[test]
    fn key_store_rejects_permissive_permissions_and_corrupt_length() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileNodeKeyStore::new(dir.path().join("private/node.key"));
        let key = NodeKeypair::from_secret_bytes([5; 32]);
        store.store_atomic(&key).unwrap();
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.load().is_err());

        let bad = dir.path().join("private/bad.key");
        fs::write(&bad, b"short").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(FileNodeKeyStore::new(bad).load().is_err());
    }

    #[test]
    fn identity_enablement_pins_and_generates_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        assert!(!config.identity_enabled());
        assert!(load_or_generate_node_identity(&config).unwrap().is_none());

        config.identity.key_path = Some(dir.path().join("private/node.key"));
        let key = load_or_generate_node_identity(&config)
            .unwrap()
            .expect("identity generated");
        let mode = fs::metadata(config.identity.key_path.as_ref().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let again = load_or_generate_node_identity(&config).unwrap().unwrap();
        assert_eq!(key.node_id(), again.node_id());

        // Pinning the same key succeeds; a different pin fails closed.
        config.identity.node_id = Some(key.node_id().to_hex());
        assert!(load_or_generate_node_identity(&config).unwrap().is_some());
        config.identity.node_id = Some(NodeKeypair::from_secret_bytes([9; 32]).node_id().to_hex());
        assert!(load_or_generate_node_identity(&config).is_err());

        // A pin without any key file refuses to silently generate a new key.
        let mut missing = NodeConfig::default();
        missing.identity.key_path = Some(dir.path().join("missing/node.key"));
        missing.identity.node_id = Some(key.node_id().to_hex());
        assert!(load_or_generate_node_identity(&missing).is_err());
    }

    #[test]
    fn identity_state_store_round_trips_and_sets_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileIdentityStateStore::for_state(dir.path());
        let mut state = IdentityState::default();
        state.trust.revocation_list_version = 3;
        store.save(&state).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(store.load().unwrap(), state);

        let bad = dir.path().join("private/bad.json");
        fs::write(&bad, b"{not json").unwrap();
        assert!(FileIdentityStateStore::new(bad).load().is_err());
    }

    #[test]
    fn operation_journal_store_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileOperationJournalStore::for_state(dir.path());
        let mut journal = OperationJournal::default();
        journal
            .begin(
                "op-1",
                "key-1",
                None,
                "exec.status",
                from_unix_secs(1_700_000_000),
            )
            .unwrap();
        store.save(&journal).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(store.load().unwrap(), journal);
    }

    #[test]
    fn enrollment_token_file_loader_rejects_bad_json_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_enrollment_token(&dir.path().join("missing.json")).is_err());
        let path = dir.path().join("token.json");
        fs::write(&path, b"not-json").unwrap();
        assert!(load_enrollment_token(&path).is_err());
    }

    fn remote_token_json(token_id: &str) -> String {
        format!(
            r#"{{"schema_version":1,"token_id":"{token_id}","kind":"single_device","tenant":"acme","trust_domain":"default","coordinator_node_id":"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394","issued_by":"user:alice","issued_at":"2023-11-14T22:13:20Z","expires_at":"2023-11-15T22:13:20Z","max_uses":1,"nonce":"{}","signature":"{}"}}"#,
            "11".repeat(32),
            "22".repeat(64)
        )
    }

    fn legacy_token_json(token_id: &str) -> String {
        format!(
            r#"{{"token_id":"{token_id}","tenant":"acme","trust_domain":"default","coordinator_node_id":"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394","issued_at":"2023-11-14T22:13:20Z","expires_at":"2023-11-15T22:13:20Z","nonce":"{}","signature":"{}"}}"#,
            "11".repeat(32),
            "22".repeat(64)
        )
    }

    #[test]
    fn token_loaders_enforce_schema_regular_file_limit_and_category_only_errors() {
        let dir = tempfile::tempdir().unwrap();
        let remote_path = dir.path().join("remote.json");
        fs::write(&remote_path, remote_token_json("a")).unwrap();
        let token = load_remote_enrollment_token(&remote_path).unwrap();
        assert_eq!(token.token_id, "a");
        // Legacy local loader refuses schema-version-1 tokens with a config error
        // directing the operator to enable remote enrollment.
        let error = load_enrollment_token(&remote_path).unwrap_err();
        assert!(
            error.to_string().contains("enrollment.remote = true"),
            "{error}"
        );

        let legacy_path = dir.path().join("legacy.json");
        fs::write(&legacy_path, legacy_token_json("b")).unwrap();
        assert_eq!(load_enrollment_token(&legacy_path).unwrap().token_id, "b");
        let error = load_remote_enrollment_token(&legacy_path).unwrap_err();
        assert_eq!(error, NodError::Enrollment(EnrollmentError::InvalidToken));

        // Bad JSON reports only the category, never serde text or contents.
        let bad_json = dir.path().join("bad.json");
        fs::write(
            &bad_json,
            format!("{{\"token_id\":\"{}\"", "secret-token-material"),
        )
        .unwrap();
        let error = load_remote_enrollment_token(&bad_json)
            .unwrap_err()
            .to_string();
        assert!(error.contains("json"), "{error}");
        assert!(!error.contains("secret-token-material"), "{error}");
        assert!(!error.contains("expected"), "{error}");

        // Symlinks are refused without opening the target.
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&remote_path, &link).unwrap();
        assert!(load_remote_enrollment_token(&link).is_err());
        assert!(load_enrollment_token(&link).is_err());

        // Oversized files are refused.
        let oversized = dir.path().join("oversized.json");
        fs::write(&oversized, vec![b' '; MAX_ENROLLMENT_TOKEN_FILE_BYTES + 1]).unwrap();
        let error = load_remote_enrollment_token(&oversized)
            .unwrap_err()
            .to_string();
        assert!(error.contains("schema"), "{error}");
    }
    #[test]
    fn revocation_list_file_loader_reads_signed_document_and_rejects_bad_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revocations.json");
        let issuer = NodeKeypair::from_secret_bytes([7; 32]);
        let revoked = NodeKeypair::from_secret_bytes([8; 32]);
        let list = RevocationList {
            version: 2,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: issuer.node_id(),
            issued_at: nod_domain::time::from_unix_secs(1_700_000_000),
            expires_at: nod_domain::time::from_unix_secs(1_700_000_600),
            entries: vec![nod_domain::identity::RevocationEntry {
                node_id: revoked.node_id(),
                revoked_at: nod_domain::time::from_unix_secs(1_700_000_000),
                grace_until: None,
                reason: "test".into(),
            }],
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        fs::write(&path, serde_json::to_vec(&list).unwrap()).unwrap();
        assert_eq!(load_revocation_list(&path).unwrap(), list);
        fs::write(&path, b"{not json").unwrap();
        assert!(load_revocation_list(&path).is_err());
        assert!(load_revocation_list(&dir.path().join("missing.json")).is_err());
    }
}
