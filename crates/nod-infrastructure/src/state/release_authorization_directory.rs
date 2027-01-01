//! Coordinator-side directory loader for customer release authorization
//! documents (`[gitops] release_authorizations_dir`, ADR-091).

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use nod_domain::errors::NodError;
use nod_domain::ports::release_authorization::ReleaseAuthorizationDirectoryPort;

/// Maximum files accepted from the configured directory.
pub const MAX_AUTHORIZATION_DIRECTORY_FILES: usize = 256;
/// Maximum size of one authorization document file (1 MiB).
pub const MAX_AUTHORIZATION_FILE_BYTES: usize = 1024 * 1024;

/// Filesystem-backed authorization directory loader.
#[derive(Debug, Clone)]
pub struct ReleaseAuthorizationDirectory {
    dir: PathBuf,
}

impl ReleaseAuthorizationDirectory {
    /// Creates a loader for `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The configured directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

#[async_trait]
impl ReleaseAuthorizationDirectoryPort for ReleaseAuthorizationDirectory {
    async fn load_documents(&self) -> Result<Vec<(String, Vec<u8>)>, NodError> {
        let entries = fs::read_dir(&self.dir).map_err(|error| {
            NodError::config(format!(
                "gitops.release_authorizations_dir `{}` cannot be read: {error}",
                self.dir.display()
            ))
        })?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                NodError::config(format!(
                    "gitops.release_authorizations_dir `{}` entry error: {error}",
                    self.dir.display()
                ))
            })?;
            let metadata = entry.metadata().map_err(|error| {
                NodError::config(format!(
                    "cannot inspect authorization file `{}`: {error}",
                    entry.path().display()
                ))
            })?;
            if !metadata.is_file() {
                continue;
            }
            names.push(entry.file_name());
        }
        names.sort();
        if names.len() > MAX_AUTHORIZATION_DIRECTORY_FILES {
            return Err(NodError::config(format!(
                "gitops.release_authorizations_dir contains {} files; maximum is {MAX_AUTHORIZATION_DIRECTORY_FILES}",
                names.len()
            )));
        }
        let mut documents = Vec::with_capacity(names.len());
        for name in names {
            let path = self.dir.join(&name);
            let metadata = fs::metadata(&path).map_err(|error| {
                NodError::config(format!(
                    "cannot inspect authorization file `{}`: {error}",
                    path.display()
                ))
            })?;
            if metadata.len() as usize > MAX_AUTHORIZATION_FILE_BYTES {
                return Err(NodError::config(format!(
                    "authorization file `{}` exceeds {MAX_AUTHORIZATION_FILE_BYTES} bytes",
                    path.display()
                )));
            }
            let bytes = fs::read(&path).map_err(|error| {
                NodError::config(format!(
                    "cannot read authorization file `{}`: {error}",
                    path.display()
                ))
            })?;
            if bytes.len() > MAX_AUTHORIZATION_FILE_BYTES {
                return Err(NodError::config(format!(
                    "authorization file `{}` exceeds {MAX_AUTHORIZATION_FILE_BYTES} bytes",
                    path.display()
                )));
            }
            documents.push((name.to_string_lossy().to_string(), bytes));
        }
        Ok(documents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loader_reads_sorted_bounded_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("b.json"), b"{}").unwrap();
        fs::write(dir.path().join("a.json"), b"{\"schema_version\":1}").unwrap();
        fs::create_dir(dir.path().join("subdir")).unwrap();
        let loader = ReleaseAuthorizationDirectory::new(dir.path());
        let docs = loader.load_documents().await.unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].0, "a.json");
        assert_eq!(docs[1].0, "b.json");
    }

    #[tokio::test]
    async fn loader_rejects_oversized_file_and_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("big.json"),
            vec![b' '; MAX_AUTHORIZATION_FILE_BYTES + 1],
        )
        .unwrap();
        let error = ReleaseAuthorizationDirectory::new(dir.path())
            .load_documents()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds"));
        let error = ReleaseAuthorizationDirectory::new(dir.path().join("missing"))
            .load_documents()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot be read"));
    }
}
