//! Vendored intent loader v1 identity and source-file detection (CFG-3 A6).
//!
//! The canonical loader is embedded in the binary together with its SHA-256
//! digest; a repository loader whose bytes differ is reported as modified
//! (`unprovable(loader_modified)`) instead of silently trusted.

use std::path::{Path, PathBuf};

/// Canonical loader v1 source (`nix/intent-loader/v1.nix`).
pub const CANONICAL_LOADER_V1: &str = include_str!("../../../../nix/intent-loader/v1.nix");

/// Embedded template copy; must stay byte-identical to the canonical loader.
pub const TEMPLATE_LOADER_V1: &str =
    include_str!("../../../../templates/device-container/nod/loader.nix");

/// Embedded SHA-256 digest of the canonical loader v1 bytes.
pub const CANONICAL_LOADER_V1_DIGEST: &str =
    "499f6a26931a52638b2874215afc7c34d75de24848acfae2dbb047136c9a3cee";

/// Loader version marker exposed by loader v1.
pub const LOADER_VERSION: &str = "1";

/// Exact first-line header of the frozen standalone module (B12/B14).
pub const FROZEN_MODULE_HEADER: &str = "# nod frozen module v1";

/// Computes the lowercase SHA-256 hex digest of bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Digest of the embedded canonical loader bytes.
pub fn canonical_loader_digest() -> String {
    sha256_hex(CANONICAL_LOADER_V1.as_bytes())
}

/// Repository-relative loader path.
pub fn loader_relative_path() -> &'static str {
    "nod/loader.nix"
}

/// Path of the loader file inside an evaluated source snapshot.
pub fn loader_path(source_path: &Path) -> PathBuf {
    source_path.join("nod").join("loader.nix")
}

/// Whether a repository-relative intents directory is the CFG-3 layout v1.
pub fn is_layout_v1_intents_dir(intents_dir: &str) -> bool {
    intents_dir.trim_matches('/') == "nod/intents"
}

/// Detected loader file state on a source snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderFileState {
    /// No `nod/loader.nix` file exists.
    Missing,
    /// The file exists and matches the embedded canonical v1 bytes.
    Canonical {
        /// SHA-256 hex digest of the file.
        digest: String,
    },
    /// The file exists but differs from the canonical v1 bytes.
    Modified {
        /// SHA-256 hex digest of the file.
        digest: String,
    },
    /// The file is a hand-owned frozen module (exact header line).
    Frozen {
        /// SHA-256 hex digest of the frozen file.
        digest: String,
    },
}

/// Whether bytes carry the exact frozen-module header line.
pub fn is_frozen_module(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.lines().next().is_some_and(|line| {
        line == FROZEN_MODULE_HEADER
            || line.starts_with(&format!("{FROZEN_MODULE_HEADER} "))
            || line.starts_with(&format!("{FROZEN_MODULE_HEADER}("))
    })
}

/// Reads and classifies `nod/loader.nix` from an evaluated source snapshot.
pub fn detect_loader_file(source_path: &Path) -> LoaderFileState {
    let path = loader_path(source_path);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let digest = sha256_hex(&bytes);
            if digest == CANONICAL_LOADER_V1_DIGEST && bytes == CANONICAL_LOADER_V1.as_bytes() {
                LoaderFileState::Canonical { digest }
            } else if is_frozen_module(&bytes) {
                LoaderFileState::Frozen { digest }
            } else {
                LoaderFileState::Modified { digest }
            }
        }
        Err(_) => LoaderFileState::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_and_template_loader_are_byte_equal_and_digest_matches() {
        assert_eq!(CANONICAL_LOADER_V1, TEMPLATE_LOADER_V1);
        assert_eq!(canonical_loader_digest(), CANONICAL_LOADER_V1_DIGEST);
        assert_eq!(CANONICAL_LOADER_V1_DIGEST.len(), 64);
        assert_eq!(LOADER_VERSION, "1");
        assert!(is_layout_v1_intents_dir("nod/intents"));
        assert!(is_layout_v1_intents_dir("nod/intents/"));
        assert!(!is_layout_v1_intents_dir("custom/intents"));
    }

    #[test]
    fn detect_loader_file_distinguishes_missing_canonical_and_modified() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path();
        assert_eq!(detect_loader_file(source), LoaderFileState::Missing);
        std::fs::create_dir_all(source.join("nod")).unwrap();
        std::fs::write(source.join("nod/loader.nix"), CANONICAL_LOADER_V1).unwrap();
        assert!(matches!(
            detect_loader_file(source),
            LoaderFileState::Canonical { .. }
        ));
        std::fs::write(source.join("nod/loader.nix"), "{ }: { }\n").unwrap();
        assert!(matches!(
            detect_loader_file(source),
            LoaderFileState::Modified { .. }
        ));
        std::fs::write(
            source.join("nod/loader.nix"),
            "# nod frozen module v1 (generated by nod config freeze)\n{ system, ... }: { }\n",
        )
        .unwrap();
        assert!(matches!(
            detect_loader_file(source),
            LoaderFileState::Frozen { .. }
        ));
        std::fs::write(source.join("nod/loader.nix"), "# nod frozen\n").unwrap();
        assert!(matches!(
            detect_loader_file(source),
            LoaderFileState::Modified { .. }
        ));
    }
}
