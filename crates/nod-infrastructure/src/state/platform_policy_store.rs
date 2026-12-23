//! File-backed signed platform policy layer (`<state>/private/platform-policy.json`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::state::shared::{ensure_state_layout, private_dir, write_atomic_private};
use nod_domain::errors::NodError;
use nod_domain::governance::SignedPolicyLayer;
use nod_domain::ports::policy_loader::PlatformPolicyStorePort;

/// On-disk platform policy document version.
pub const PLATFORM_POLICY_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlatformPolicyFile {
    version: u32,
    layer: SignedPolicyLayer,
}

/// Private platform policy store with mode 0600 and atomic replace.
#[derive(Debug, Clone)]
pub struct PrivatePlatformPolicyStore {
    base: PathBuf,
    path: PathBuf,
}

impl PrivatePlatformPolicyStore {
    /// Builds a store rooted at `state_dir`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let base = state_dir.as_ref().to_path_buf();
        let path = private_dir(&base).join("platform-policy.json");
        Self { base, path }
    }

    /// Path of the persisted platform policy file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl PlatformPolicyStorePort for PrivatePlatformPolicyStore {
    fn load(&self) -> Result<Option<SignedPolicyLayer>, NodError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read platform policy {}: {error}",
                    self.path.display()
                )))
            }
        };
        let file: PlatformPolicyFile = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "invalid platform policy {}: {error}",
                self.path.display()
            ))
        })?;
        if file.version != PLATFORM_POLICY_FORMAT_VERSION {
            return Err(NodError::config(format!(
                "unsupported platform policy version {} in {} (expected {})",
                file.version,
                self.path.display(),
                PLATFORM_POLICY_FORMAT_VERSION
            )));
        }
        Ok(Some(file.layer))
    }

    fn save(&self, layer: &SignedPolicyLayer) -> Result<(), NodError> {
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state layout {}: {error}",
                self.base.display()
            ))
        })?;
        let raw = serde_json::to_vec_pretty(&PlatformPolicyFile {
            version: PLATFORM_POLICY_FORMAT_VERSION,
            layer: layer.clone(),
        })
        .map_err(|error| NodError::config(format!("cannot serialize platform policy: {error}")))?;
        write_atomic_private(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write platform policy {}: {error}",
                self.path.display()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::governance::PolicyDocument;
    use nod_domain::identity::{NodeKeypair, Nonce, Signature};
    use nod_domain::time::from_unix_secs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn platform_policy_round_trips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = PrivatePlatformPolicyStore::new(dir.path());
        let key = NodeKeypair::from_secret_bytes([8; 32]);
        let mut layer = SignedPolicyLayer {
            version: 2,
            policy: PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([1; 32]),
            signer: key.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        layer.sign(&key).unwrap();
        store.save(&layer).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(store.load().unwrap(), Some(layer));
    }
}
