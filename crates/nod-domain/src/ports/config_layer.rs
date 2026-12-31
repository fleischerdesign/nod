//! Ports for the read-only configuration layer (CFG-2, spec §17.2.2).
//!
//! Domain/application depend on these port shapes only. All Nix syntax and
//! evaluator-specific snippets live in infrastructure adapters.

use std::path::Path;

use async_trait::async_trait;

use crate::config_layer::{
    EvalCacheKey, EvalEnvironment, EvalRequest, Observation, SourceState, SurfaceCapabilities,
    SurfaceQuery, SystemRef,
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
}

/// Convenience alias for a source snapshot returned by source resolution.
pub type ResolvedSnapshot = SourceSnapshot;
