//! File-backed Nix cache signer.
//!
//! Secret keys live only in `0600` files referenced by node configuration;
//! they are never logged, serialized or included in audit/schema output. The
//! adapter implements the generic signer port so a hosted deployment can bind
//! KMS/HSM instead.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nod_domain::cache::nix::{parse_nix_signing_key, NixSigningKey};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheNixSignerPort;

/// File-backed signer holding one or more active Nix signing keys.
pub struct FileCacheSigner {
    keys: Vec<NixSigningKey>,
    paths: Vec<PathBuf>,
}

impl std::fmt::Debug for FileCacheSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileCacheSigner")
            .field(
                "key_names",
                &self
                    .keys
                    .iter()
                    .map(NixSigningKey::key_name)
                    .collect::<Vec<_>>(),
            )
            .field("paths", &self.paths)
            .finish()
    }
}

impl FileCacheSigner {
    /// Loads and validates signing keys from files. Each file must be readable
    /// only by its owner (`0600` on Unix).
    pub fn from_paths(paths: &[PathBuf]) -> Result<Arc<Self>, NodError> {
        let mut keys = Vec::new();
        let mut names = BTreeSet::new();
        for path in paths {
            let key = load_signing_key(path)?;
            if !names.insert(key.key_name().to_string()) {
                return Err(NodError::config(format!(
                    "duplicate Nix signing key name `{}`",
                    key.key_name()
                )));
            }
            keys.push(key);
        }
        Ok(Arc::new(Self {
            keys,
            paths: paths.to_vec(),
        }))
    }

    /// Active public keys (`<name>:<base64>`).
    pub fn public_keys(&self) -> Vec<String> {
        self.keys.iter().map(NixSigningKey::public_key).collect()
    }
}

fn load_signing_key(path: &Path) -> Result<NixSigningKey, NodError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path).map_err(|error| {
            NodError::config(format!(
                "cannot read Nix signing key {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(NodError::config(format!(
                "Nix signing key {} is not a regular file",
                path.display()
            )));
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(NodError::config(format!(
                "Nix signing key {} must have mode 0600 (not group/other accessible)",
                path.display()
            )));
        }
    }
    let raw = std::fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read Nix signing key {}: {error}",
            path.display()
        ))
    })?;
    parse_nix_signing_key(&raw)
        .map_err(|_| NodError::config(format!("invalid Nix signing key file {}", path.display())))
}

impl CacheNixSignerPort for FileCacheSigner {
    fn sign_fingerprint(&self, fingerprint: &str) -> Result<Vec<String>, NodError> {
        Ok(self
            .keys
            .iter()
            .map(|key| key.sign_fingerprint(fingerprint))
            .collect())
    }

    fn public_keys(&self) -> Vec<String> {
        self.public_keys()
    }

    fn sign_fingerprint_for_keys(
        &self,
        fingerprint: &str,
        key_names: &[String],
    ) -> Result<Vec<String>, NodError> {
        let mut out = Vec::with_capacity(key_names.len());
        for name in key_names {
            let key = self
                .keys
                .iter()
                .find(|key| key.key_name() == name)
                .ok_or_else(|| {
                    NodError::config(format!(
                        "cache signing key `{name}` is not loaded by the signer"
                    ))
                })?;
            out.push(key.sign_fingerprint(fingerprint));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::cache::verify_nix_fingerprint;

    #[test]
    fn loads_0600_key_and_rejects_insecure_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.key");
        let raw = "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==";
        std::fs::write(&path, raw).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let error = FileCacheSigner::from_paths(std::slice::from_ref(&path)).unwrap_err();
        assert!(error.to_string().contains("0600"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let signer = FileCacheSigner::from_paths(&[path]).unwrap();
        assert_eq!(signer.public_keys().len(), 1);
        assert!(!format!("{signer:?}").contains("+YOT"));
        let signature = signer.sign_fingerprint("fingerprint").unwrap();
        assert!(verify_nix_fingerprint("fingerprint", &signature, &signer.public_keys()).unwrap());
    }
}
