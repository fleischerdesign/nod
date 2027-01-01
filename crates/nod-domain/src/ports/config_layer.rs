//! Ports for the read-only configuration layer (CFG-2, spec §17.2.2).
//!
//! Domain/application depend on these port shapes only. All Nix syntax and
//! evaluator-specific snippets live in infrastructure adapters.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;

use crate::config_gate::GateRecord;
use crate::config_intent::{IntentSet, IntentWrite, RestoreReport, WriteReceipt};
use crate::config_layer::{
    EvalCacheKey, EvalEnvironment, EvalRequest, LoaderFileDetection, Observation, SourceState,
    SurfaceCapabilities, SurfaceQuery, SystemRef,
};
use crate::config_workspace::{
    CommitIntentDiff, CommitReceipt, CommitSpec, EvidenceRecord, HeadRef, RevInfo, WorkspaceWrite,
};
use crate::errors::NodError;
use crate::gitops::SourceSnapshot;

/// Minimal intent-scan result used by conditional level 1 proof.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IntentScan {
    /// One record per scanned intent: `(id, optional explicit systems scope)`.
    /// `None` means the intent applies to every discovered system.
    pub intents: Vec<IntentRecord>,
}

/// One minimally scanned intent document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentRecord {
    /// Intent id.
    pub id: String,
    /// Systems explicitly in scope; `None` applies to all systems.
    pub systems: Option<Vec<String>>,
}

impl IntentScan {
    /// Expected ids for one system, sorted and deduplicated.
    pub fn expected_ids(&self, system: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .intents
            .iter()
            .filter(|intent| match &intent.systems {
                Some(systems) => systems.iter().any(|name| name == system),
                None => true,
            })
            .map(|intent| intent.id.clone())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }
}

/// One surface adapter (for example a flake-based surface).
#[async_trait]
pub trait SurfaceAdapterPort: Send + Sync {
    /// Open surface id.
    fn surface_id(&self) -> &str;

    /// Static surface capabilities.
    fn capabilities(&self) -> SurfaceCapabilities;

    /// Cheap evaluator environment probe (no full evaluation).
    async fn eval_environment(&self, source: &SourceState) -> Result<EvalEnvironment, NodError>;

    /// Discovers systems on this surface.
    async fn discover_systems(
        &self,
        source: &SourceState,
        env: &EvalEnvironment,
    ) -> Result<Vec<SystemRef>, NodError>;

    /// Executes one typed query against one system.
    async fn query(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        env: &EvalEnvironment,
        raw: bool,
    ) -> Result<Observation, NodError>;

    /// Executes one typed query against the loader-disabled base view of the
    /// candidate tree. Adapters with `capabilities().base_view == true`
    /// override this; the default fails honestly rather than silently
    /// returning the candidate observation as a base view.
    async fn query_base_view(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        env: &EvalEnvironment,
        raw: bool,
    ) -> Result<Observation, NodError> {
        let _ = (source, system, query, env, raw);
        Err(NodError::config_layer(
            "config.query_unsupported",
            "surface does not expose a loader-disabled base view",
        ))
    }

    /// Mechanism through which systems are discovered (coverage metadata).
    fn discovered_via(&self) -> String {
        self.surface_id().to_string()
    }

    /// Surfaces/coverage limitations reported statically by this adapter.
    fn coverage_limitations(&self) -> Vec<String> {
        Vec::new()
    }

    /// Unsupported surface labels reported statically by this adapter.
    fn unsupported_surfaces(&self) -> Vec<String> {
        Vec::new()
    }

    /// Renders a readable Nix preview of the applicable intents for a system.
    fn render(&self, _intent_set: &IntentSet, _system: &str) -> String {
        String::new()
    }

    /// Option path prefixes reserved by this surface's own loader/options.
    fn reserved_prefixes(&self) -> Vec<Vec<String>> {
        Vec::new()
    }

    /// Option path prefixes defining selector labels (CFG-4b C17).
    fn selector_label_prefixes(&self) -> Vec<Vec<String>> {
        Vec::new()
    }

    /// Detects the vendored loader file on an evaluated source snapshot.
    fn loader_file_detection(&self, _source: &SourceState) -> LoaderFileDetection {
        LoaderFileDetection::Unknown
    }

    /// Renders the frozen standalone module format (B12) covering the given
    /// systems. Read-only export and freeze share this renderer.
    fn render_frozen(&self, _intent_set: &IntentSet, _systems: &[String]) -> String {
        String::new()
    }

    /// Canonical loader v2 bytes for this surface's layout v1 scaffold.
    /// `None` when the surface cannot scaffold (init refuses).
    fn canonical_loader_bytes(&self) -> Option<&'static str> {
        None
    }

    /// Canonical loader bytes for an explicit version marker.
    fn canonical_loader_bytes_for(&self, version: &str) -> Option<&'static str> {
        if version == "2" {
            self.canonical_loader_bytes()
        } else {
            None
        }
    }

    /// Returns repo-specific guidance text for placing an anchor for a
    /// system. nod never inserts the anchor itself (B3).
    fn anchor_guidance(&self, system: &SystemRef) -> String {
        format!(
            "(import ./nod/loader.nix {{ system = {}; }})",
            serde_json::to_string(&system.name).unwrap_or_else(|_| format!("\"{}\"", system.name))
        )
    }
}

/// Typed evaluation engine used by surface adapters.
#[async_trait]
pub trait EvaluationPort: Send + Sync {
    /// Probes the evaluator environment and performs read-only lock preflight.
    async fn probe_environment(&self, request: &EvalRequest) -> Result<EvalEnvironment, NodError>;

    /// Executes one typed query and returns its observation.
    async fn execute(&self, request: EvalRequest) -> Result<Observation, NodError>;
}

/// Process-local evaluation cache (never persistent or cross-tenant).
#[async_trait]
pub trait EvalCachePort: Send + Sync {
    /// Returns a cached observation, if present.
    async fn get(&self, key: &EvalCacheKey) -> Result<Option<Observation>, NodError>;

    /// Stores one observation in the cache.
    async fn put(&self, key: EvalCacheKey, observation: Observation) -> Result<(), NodError>;
}

/// Read-only source resolution subset (spec §17.2.2).
#[async_trait]
pub trait SourceFetchPort: Send + Sync {
    /// Resolves `rev` to a full Git commit id (`<rev>^{commit}`). No fetch.
    async fn resolve_revision(&self, repo: &Path, rev: &str) -> Result<String, NodError>;

    /// Resolves an immutable, pinned base snapshot for a revision.
    async fn source_at_revision(&self, repo: &Path, rev: &str) -> Result<SourceState, NodError>;

    /// Whether `ancestor` is an ancestor of `descendant` in the local Git
    /// repository (CFG-4c E11).
    async fn is_ancestor(
        &self,
        _repo: &Path,
        _ancestor: &str,
        _descendant: &str,
    ) -> Result<bool, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "source resolver does not support ancestry checks",
        ))
    }

    /// Resolves the candidate working-tree source state (tracked edits only;
    /// untracked files counted but never included).
    async fn working_tree_source(&self, repo: &Path) -> Result<SourceState, NodError>;

    /// Resolves the local HEAD commit, when the path is a Git repository.
    async fn head_revision(&self, repo: &Path) -> Result<Option<String>, NodError> {
        match self.resolve_revision(repo, "HEAD").await {
            Ok(commit) => Ok(Some(commit)),
            Err(_) => Ok(None),
        }
    }

    /// Minimal read-only intent id/scope scan for conditional level 1.
    ///
    /// Returns `Ok(None)` when intent data is absent/unreadable or carries an
    /// unsupported shape (the caller reports `intent_schema_deferred`).
    async fn scan_intents(&self, _repo: &Path) -> Result<Option<IntentScan>, NodError> {
        Ok(None)
    }

    /// SHA-256 hex digest of `flake.lock` bytes for the proposal digest.
    async fn lock_digest(&self, _source: &SourceState) -> Result<String, NodError> {
        Ok("none".to_string())
    }

    /// Reads and validates the full intent set from an evaluated snapshot.
    async fn read_intent_set(&self, _source: &SourceState) -> Result<IntentSet, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "source resolver does not support full intent reads",
        ))
    }
}

/// Marker trait for an acquired workspace lock guard.
pub trait IntentLockGuard: Send + Sync {}

/// Git working-tree intent repository port (CFG-3 A13).
#[async_trait]
pub trait IntentRepoPort: Send + Sync {
    /// Takes the cross-process config workspace lock (`<git-common-dir>/nod-config.lock`).
    async fn lock(
        &self,
        repo: &Path,
        timeout: Duration,
    ) -> Result<Box<dyn IntentLockGuard>, NodError>;

    /// Reads and validates the intent set from an evaluated source snapshot.
    async fn read_intents(&self, source: &SourceState) -> Result<IntentSet, NodError>;

    /// Refuses unstaged/ignored/unsafe target paths before writing.
    async fn preflight(&self, repo: &Path, paths: &[String]) -> Result<(), NodError>;

    /// Whether a repository-relative path exists as a tracked file/dir (CFG-4b C9).
    async fn path_tracked(&self, _repo: &Path, _path: &str) -> Result<bool, NodError> {
        Ok(false)
    }

    /// Whether a repository-relative path is a tracked regular file at HEAD
    /// (CFG-4c E5). The default conservatively falls back to `path_tracked`.
    async fn path_tracked_regular_at_head(
        &self,
        repo: &Path,
        path: &str,
    ) -> Result<bool, NodError> {
        self.path_tracked(repo, path).await
    }

    /// Applies a verified patch through `git apply --check --index` and
    /// `git apply --index`, returning a byte/index-exact restore receipt for
    /// the touched paths (CFG-4c E5/A13).
    async fn apply_patch(
        &self,
        _repo: &Path,
        _patch: &[u8],
        _touched_paths: &[String],
    ) -> Result<WriteReceipt, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support verified patch application",
        ))
    }

    /// Writes atomically, stages touched paths and returns a restore receipt.
    async fn write(&self, repo: &Path, writes: &[IntentWrite]) -> Result<WriteReceipt, NodError>;

    /// Restores touched paths byte- and index-exact from a receipt.
    async fn restore(&self, repo: &Path, receipt: &WriteReceipt)
        -> Result<RestoreReport, NodError>;

    /// Fingerprints repository status excluding the touched intent paths.
    async fn status_fingerprint(&self, repo: &Path, exclude: &[String])
        -> Result<String, NodError>;

    /// Writes allowlisted nod paths atomically and stages them (CFG-4a).
    async fn write_paths(
        &self,
        _repo: &Path,
        _writes: &[WorkspaceWrite],
    ) -> Result<WriteReceipt, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support workspace path writes",
        ))
    }

    /// Current Git index tree id (`git write-tree`).
    async fn index_tree(&self, _repo: &Path) -> Result<String, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support index tree reads",
        ))
    }

    /// Current HEAD commit and branch, if attached.
    async fn head_ref(&self, _repo: &Path) -> Result<HeadRef, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support head ref reads",
        ))
    }

    /// Whether working-tree tracked changes are absent outside the given
    /// paths and the given paths have no unstaged edits.
    async fn tracked_clean_except(
        &self,
        _repo: &Path,
        _paths: &[String],
    ) -> Result<bool, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support tracked cleanliness checks",
        ))
    }

    /// Creates a commit and updates the target ref compare-and-set.
    async fn commit(&self, _repo: &Path, _spec: &CommitSpec) -> Result<CommitReceipt, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support commits",
        ))
    }

    /// Restores the given paths in index and working tree to HEAD.
    async fn restore_to_head(&self, _repo: &Path, _paths: &[String]) -> Result<(), NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support restore to HEAD",
        ))
    }

    /// Reads the intent-only diff of one single-parent commit.
    async fn commit_intent_diff(
        &self,
        _repo: &Path,
        _rev: &str,
    ) -> Result<CommitIntentDiff, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support commit diffs",
        ))
    }

    /// Reads tree and parents of one revision (commit recovery/binding).
    async fn rev_info(&self, _repo: &Path, _rev: &str) -> Result<RevInfo, NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "intent repository adapter does not support revision info",
        ))
    }
}

/// Evidence record cache port (CFG-4a B9).
#[async_trait]
pub trait EvidenceStorePort: Send + Sync {
    /// Stores one evidence record atomically, pruning to the newest 64.
    async fn put(&self, repo: &Path, record: &EvidenceRecord) -> Result<(), NodError>;

    /// Loads one evidence record by proposal digest.
    async fn get(&self, repo: &Path, digest: &str) -> Result<Option<EvidenceRecord>, NodError>;

    /// Deletes one evidence record after a successful commit.
    async fn remove(&self, repo: &Path, digest: &str) -> Result<(), NodError>;

    /// Returns the newest evidence record, when any exists.
    async fn latest(&self, _repo: &Path) -> Result<Option<EvidenceRecord>, NodError> {
        Ok(None)
    }

    /// Writes one gate record atomically under
    /// `<git-common-dir>/nod-config/gates` (CFG-4c E13).
    async fn put_gate(&self, _repo: &Path, _record: &GateRecord) -> Result<(), NodError> {
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "evidence store does not support gate records",
        ))
    }

    /// Loads one gate record by its digest.
    async fn get_gate(&self, _repo: &Path, _digest: &str) -> Result<Option<GateRecord>, NodError> {
        Ok(None)
    }

    /// Lists gate records newest-first.
    async fn list_gates(&self, _repo: &Path) -> Result<Vec<GateRecord>, NodError> {
        Ok(Vec::new())
    }

    /// Returns the newest gate record, when any exists.
    async fn latest_gate(&self, repo: &Path) -> Result<Option<GateRecord>, NodError> {
        Ok(self.list_gates(repo).await?.into_iter().next())
    }
}

/// Convenience alias for a source snapshot returned by source resolution.
pub type ResolvedSnapshot = SourceSnapshot;
