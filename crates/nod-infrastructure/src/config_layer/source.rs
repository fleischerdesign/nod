//! Read-only Git source resolution for the configuration layer (CFG-2).
//!
//! Base revisions resolve through the existing evaluator snapshot helpers
//! (with read-only lock flags); the candidate is the working tree with tracked
//! modifications only. Untracked files are counted but never included.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::process::Command;

use nod_domain::config_intent::IntentSet;
use nod_domain::config_layer::SourceState;
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::ports::config_layer::{IntentRecord, IntentScan, SourceFetchPort};

use crate::nix::cli_evaluator::NixCliEvaluator;

/// Snapshot provider abstraction used by [`GitSourceFetch`].
#[async_trait]
pub trait SnapshotProvider: Send + Sync {
    /// Resolves the candidate checkout snapshot.
    async fn candidate(
        &self,
        repo: &Path,
        fallback_revision: &str,
    ) -> Result<SourceSnapshot, NodError>;

    /// Resolves a pinned snapshot for a Git commit.
    async fn at_revision(&self, repo: &Path, revision: &str) -> Result<SourceSnapshot, NodError>;
}

#[async_trait]
impl SnapshotProvider for NixCliEvaluator {
    async fn candidate(
        &self,
        repo: &Path,
        fallback_revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        self.resolve_source_snapshot_read_only(repo, fallback_revision)
            .await
    }

    async fn at_revision(&self, repo: &Path, revision: &str) -> Result<SourceSnapshot, NodError> {
        self.resolve_source_snapshot_at_revision_read_only(repo, revision)
            .await
    }
}

/// Git-backed read-only source resolution.
pub struct GitSourceFetch {
    provider: Arc<dyn SnapshotProvider>,
    intents_dir: String,
    git_binary: String,
}

impl GitSourceFetch {
    /// Builds the production source resolver using the Nix CLI snapshot
    /// helpers and the configured intents-directory prefix.
    pub fn new(intents_dir: impl Into<String>) -> Self {
        Self {
            provider: Arc::new(NixCliEvaluator::new()),
            intents_dir: intents_dir.into(),
            git_binary: "git".to_string(),
        }
    }

    /// Builds a source resolver with an injected snapshot provider and git
    /// binary (tests).
    pub fn with_provider(
        provider: Arc<dyn SnapshotProvider>,
        intents_dir: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            intents_dir: intents_dir.into(),
            git_binary: "git".to_string(),
        }
    }

    /// Overrides the git executable (tests).
    pub fn with_git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self
    }

    async fn git_raw(&self, repo: &Path, args: &[&str]) -> Result<std::process::Output, NodError> {
        let mut command = Command::new(&self.git_binary);
        command
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0");
        command.output().await.map_err(|error| {
            NodError::config_layer(
                "config.base_unavailable",
                format!("cannot run git: {error}"),
            )
        })
    }

    async fn is_git_repo(&self, repo: &Path) -> bool {
        self.git_raw(repo, &["rev-parse", "--is-inside-work-tree"])
            .await
            .is_ok_and(|output| {
                output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true"
            })
    }

    async fn ensure_repo_root(&self, repo: &Path) -> Result<(), NodError> {
        let output = self
            .git_raw(repo, &["rev-parse", "--show-toplevel"])
            .await
            .map_err(|_| {
                NodError::config_layer(
                    "config.repository_unsupported",
                    "cannot resolve the git toplevel",
                )
            })?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "cannot resolve the git toplevel",
            ));
        }
        let top = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let repo_canonical = std::fs::canonicalize(repo).map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve repository `{}`: {error}", repo.display()),
            )
        })?;
        let top_canonical = std::fs::canonicalize(&top).map_err(|error| {
            NodError::config_layer(
                "config.repository_unsupported",
                format!("cannot resolve git toplevel `{top}`: {error}"),
            )
        })?;
        if repo_canonical != top_canonical {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                format!(
                    "flake root `{}` must equal the git toplevel `{}`",
                    repo_canonical.display(),
                    top_canonical.display()
                ),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl SourceFetchPort for GitSourceFetch {
    async fn resolve_revision(&self, repo: &Path, rev: &str) -> Result<String, NodError> {
        let rev = rev.trim();
        if rev.is_empty() {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                "base revision must not be empty",
            ));
        }
        let spec = format!("{rev}^{{commit}}");
        let output = self
            .git_raw(repo, &["rev-parse", "--verify", &spec])
            .await
            .map_err(|_| {
                NodError::config_layer(
                    "config.base_unavailable",
                    format!("cannot resolve base revision '{rev}'"),
                )
            })?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                format!("cannot resolve base revision '{rev}' to a Git commit"),
            ));
        }
        let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if commit.is_empty() {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                format!("cannot resolve base revision '{rev}' to a Git commit"),
            ));
        }
        Ok(commit)
    }

    async fn source_at_revision(&self, repo: &Path, rev: &str) -> Result<SourceState, NodError> {
        let commit = self.resolve_revision(repo, rev).await?;
        let mut snapshot = self
            .provider
            .at_revision(repo, &commit)
            .await
            .map_err(|_| {
                NodError::config_layer(
                    "config.base_unavailable",
                    format!("base revision '{rev}' is not available as a pinned source snapshot"),
                )
            })?;
        if !snapshot.pinned || !snapshot.source_path.exists() {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                format!("base revision '{rev}' did not materialize a pinned source snapshot"),
            ));
        }
        snapshot.revision = commit.clone();
        let tree = self
            .git_raw(repo, &["rev-parse", &format!("{commit}^{{tree}}")])
            .await
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|tree| !tree.is_empty());
        Ok(SourceState {
            snapshot,
            dirty: false,
            untracked_count: 0,
            untracked_included: false,
            tree,
        })
    }

    async fn is_ancestor(
        &self,
        repo: &Path,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, NodError> {
        if ancestor.trim().is_empty()
            || descendant.trim().is_empty()
            || ancestor.starts_with('-')
            || descendant.starts_with('-')
        {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "invalid revision for ancestry check",
            ));
        }
        let output = self
            .git_raw(repo, &["merge-base", "--is-ancestor", ancestor, descendant])
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(NodError::config_layer(
                "config.repository_unsupported",
                format!(
                    "git merge-base failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            )),
        }
    }

    async fn working_tree_source(&self, repo: &Path) -> Result<SourceState, NodError> {
        if !self.is_git_repo(repo).await {
            let snapshot = self
                .provider
                .candidate(repo, "")
                .await
                .unwrap_or_else(|_| SourceSnapshot::checkout("unpinned", repo));
            return Ok(SourceState {
                snapshot,
                dirty: false,
                untracked_count: 0,
                untracked_included: false,
                tree: None,
            });
        }
        self.ensure_repo_root(repo).await?;
        let head = self
            .git_raw(repo, &["rev-parse", "HEAD"])
            .await
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default();
        let dirty = self
            .git_raw(repo, &["status", "--porcelain", "--untracked-files=no"])
            .await
            .ok()
            .filter(|output| output.status.success())
            .map(|output| !output.stdout.is_empty())
            .unwrap_or(false);
        let untracked_count = self
            .git_raw(repo, &["ls-files", "--others", "--exclude-standard"])
            .await
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count() as u32
            })
            .unwrap_or(0);
        let tree = if dirty {
            None
        } else if !head.is_empty() {
            self.git_raw(repo, &["rev-parse", &format!("{head}^{{tree}}")])
                .await
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .filter(|tree| !tree.is_empty())
        } else {
            None
        };
        let snapshot = self
            .provider
            .candidate(repo, &head)
            .await
            .unwrap_or_else(|_| SourceSnapshot::checkout(head.clone(), repo));
        Ok(SourceState {
            snapshot,
            dirty,
            untracked_count,
            untracked_included: false,
            tree,
        })
    }

    async fn lock_digest(&self, source: &SourceState) -> Result<String, NodError> {
        let path = source.snapshot.source_path.join("flake.lock");
        match std::fs::read(path) {
            Ok(bytes) => Ok(super::loader::sha256_hex(&bytes)),
            Err(_) => Ok("none".to_string()),
        }
    }

    async fn read_intent_set(&self, source: &SourceState) -> Result<IntentSet, NodError> {
        use nod_domain::ports::config_layer::IntentRepoPort;
        let repo = super::intent_repo::GitIntentRepo::new(self.intents_dir.clone());
        repo.read_intents(source).await
    }

    async fn scan_intents(&self, repo: &Path) -> Result<Option<IntentScan>, NodError> {
        let dir: PathBuf = repo.join(self.intents_dir.trim_matches('/'));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some(IntentScan::default()))
            }
            Err(_) => return Ok(None),
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                return Ok(None);
            };
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            paths.push(path);
        }
        paths.sort();
        let mut intents = Vec::new();
        for path in paths {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                return Ok(None);
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                return Ok(None);
            };
            let Some(object) = value.as_object() else {
                return Ok(None);
            };
            let Some(id) = object
                .get("id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                return Ok(None);
            };
            let schema_version = object
                .get("schema_version")
                .and_then(|value| value.as_u64());
            if matches!(schema_version, Some(version) if version != 1 && version != 2) {
                return Ok(None);
            }
            let systems = match object.get("scope") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::Object(scope)) => {
                    if scope.keys().any(|key| {
                        key != "systems" && !(key == "selector" && schema_version != Some(1))
                    }) {
                        return Ok(None);
                    }
                    match scope.get("systems") {
                        None | Some(serde_json::Value::Null) => None,
                        Some(serde_json::Value::Array(items)) => {
                            let mut names = Vec::with_capacity(items.len());
                            for item in items {
                                let Some(name) =
                                    item.as_str().filter(|name| !name.trim().is_empty())
                                else {
                                    return Ok(None);
                                };
                                names.push(name.to_string());
                            }
                            Some(names)
                        }
                        Some(_) => return Ok(None),
                    }
                }
                Some(_) => return Ok(None),
            };
            intents.push(IntentRecord {
                id: id.to_string(),
                systems,
            });
        }
        let mut ids = std::collections::BTreeSet::new();
        if intents.iter().any(|intent| !ids.insert(intent.id.clone())) {
            return Ok(None);
        }
        intents.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(Some(IntentScan { intents }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_layer::EvalLimits;

    struct FakeProvider;

    #[async_trait]
    impl SnapshotProvider for FakeProvider {
        async fn candidate(
            &self,
            repo: &Path,
            fallback_revision: &str,
        ) -> Result<SourceSnapshot, NodError> {
            Ok(SourceSnapshot {
                revision: if fallback_revision.is_empty() {
                    "dirtyRev".to_string()
                } else {
                    format!("{fallback_revision}-dirty")
                },
                source_path: repo.to_path_buf(),
                digest: Some("sha256-test".into()),
                pinned: false,
            })
        }

        async fn at_revision(
            &self,
            repo: &Path,
            revision: &str,
        ) -> Result<SourceSnapshot, NodError> {
            Ok(SourceSnapshot {
                revision: revision.to_string(),
                source_path: repo.to_path_buf(),
                digest: Some("sha256-base".into()),
                pinned: true,
            })
        }
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn working_tree_tracks_dirty_untracked_and_base_revision() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q"]);
        std::fs::write(repo.join("flake.nix"), "{}").unwrap();
        git(repo, &["add", "flake.nix"]);
        git(repo, &["commit", "-qm", "init"]);
        let fetch = GitSourceFetch::with_provider(Arc::new(FakeProvider), "nod/intents");
        let clean = fetch.working_tree_source(repo).await.unwrap();
        assert!(!clean.dirty);
        assert_eq!(clean.untracked_count, 0);
        assert!(!clean.untracked_included);
        assert!(clean.tree.is_some());
        let head = fetch.resolve_revision(repo, "HEAD").await.unwrap();
        assert_eq!(head.len(), 40);
        let base = fetch.source_at_revision(repo, "HEAD").await.unwrap();
        assert!(base.snapshot.pinned);
        assert_eq!(base.snapshot.revision, head);
        assert!(!base.dirty);

        std::fs::write(repo.join("flake.nix"), "{ }").unwrap();
        std::fs::write(repo.join("untracked.txt"), "x").unwrap();
        let dirty = fetch.working_tree_source(repo).await.unwrap();
        assert!(dirty.dirty);
        assert_eq!(dirty.untracked_count, 1);
        assert!(!dirty.untracked_included);
        assert!(dirty.tree.is_none());
        assert_eq!(dirty.snapshot.revision, format!("{head}-dirty"));

        let missing = fetch
            .resolve_revision(repo, "does-not-exist")
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            NodError::ConfigLayer { ref code, .. } if code == "config.base_unavailable"
        ));
    }

    #[tokio::test]
    async fn scan_intents_reads_minimal_id_and_scope() {
        let dir = tempfile::tempdir().unwrap();
        let intents = dir.path().join("nod/intents");
        std::fs::create_dir_all(&intents).unwrap();
        std::fs::write(
            intents.join("a.json"),
            r#"{"id":"alpha","scope":{"systems":["atlas"]}}"#,
        )
        .unwrap();
        std::fs::write(intents.join("b.json"), r#"{"id":"beta"}"#).unwrap();
        let fetch = GitSourceFetch::with_provider(Arc::new(FakeProvider), "nod/intents");
        let scan = fetch.scan_intents(dir.path()).await.unwrap().unwrap();
        assert_eq!(scan.expected_ids("atlas"), vec!["alpha", "beta"]);
        assert_eq!(scan.expected_ids("other"), vec!["beta"]);

        std::fs::write(intents.join("c.json"), "{ not json").unwrap();
        assert!(fetch.scan_intents(dir.path()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn scan_intents_missing_directory_is_empty_scan() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = GitSourceFetch::with_provider(Arc::new(FakeProvider), "nod/intents");
        let scan = fetch.scan_intents(dir.path()).await.unwrap().unwrap();
        assert!(scan.intents.is_empty());
        let _ = EvalLimits::default();
    }
}
