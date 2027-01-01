//! NixOS flake surface adapter for CFG-2 (the only supported surface).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use nod_domain::config_intent::IntentSet;
use nod_domain::config_layer::{
    EvalCacheKey, EvalEnvironment, EvalLimits, EvalRequest, LoaderFileDetection, Observation,
    SourceState, SurfaceCapabilities, SurfaceQuery, SystemRef,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::{EvalCachePort, EvaluationPort, SurfaceAdapterPort};

use super::evaluation::{nixos_capabilities, NixCliEvaluation};
use super::loader::{detect_loader_file, LoaderFileState};
use super::render::{render_frozen_module, render_intent_set};

/// NixOS flake surface adapter backed by the typed Nix CLI evaluator.
pub struct NixOsSurfaceAdapter {
    evaluation: Arc<NixCliEvaluation>,
    cache: Option<Arc<dyn EvalCachePort>>,
    unsupported: Mutex<BTreeSet<String>>,
}

impl NixOsSurfaceAdapter {
    /// Builds the adapter over an evaluator.
    pub fn new(evaluation: Arc<NixCliEvaluation>) -> Self {
        Self {
            evaluation,
            cache: None,
            unsupported: Mutex::new(BTreeSet::new()),
        }
    }

    /// Binds a process-local evaluation cache.
    pub fn with_cache(mut self, cache: Arc<dyn EvalCachePort>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Builds the adapter with an explicit evaluator configuration.
    pub fn from_config(
        limits: EvalLimits,
        redaction: Option<nod_domain::config_layer::RedactionRules>,
        intents_dir: impl Into<String>,
    ) -> Self {
        Self::new(Arc::new(NixCliEvaluation::new(
            limits,
            redaction,
            intents_dir,
        )))
    }

    fn source_digest(source: &SourceState) -> String {
        if let Some(digest) = &source.snapshot.digest {
            return digest.clone();
        }
        if let Some(tree) = &source.tree {
            return format!("tree:{tree}");
        }
        format!(
            "rev:{}:dirty={}:untracked={}",
            source.snapshot.revision, source.dirty, source.untracked_count
        )
    }

    fn lock_digest(source_path: &std::path::Path) -> String {
        let path = source_path.join("flake.lock");
        match std::fs::read(path) {
            Ok(bytes) => {
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                let digest = hasher.finalize();
                let mut out = String::with_capacity(64);
                for byte in digest {
                    use std::fmt::Write;
                    let _ = write!(out, "{byte:02x}");
                }
                out
            }
            Err(_) => "none".to_string(),
        }
    }
}

#[async_trait]
impl SurfaceAdapterPort for NixOsSurfaceAdapter {
    fn surface_id(&self) -> &str {
        "nixos"
    }

    fn capabilities(&self) -> SurfaceCapabilities {
        nixos_capabilities()
    }

    async fn eval_environment(&self, source: &SourceState) -> Result<EvalEnvironment, NodError> {
        let request = EvalRequest {
            source: source.clone(),
            surface_id: self.surface_id().to_string(),
            system: None,
            query: SurfaceQuery::Marker,
            env: EvalEnvironment::default(),
            raw: false,
            base_view: false,
        };
        self.evaluation.probe_environment(&request).await
    }

    async fn discover_systems(
        &self,
        source: &SourceState,
        _env: &EvalEnvironment,
    ) -> Result<Vec<SystemRef>, NodError> {
        let (systems, unsupported) = self
            .evaluation
            .discover_systems(&source.snapshot.source_path)
            .await?;
        if let Ok(mut set) = self.unsupported.lock() {
            for label in unsupported {
                set.insert(label);
            }
        }
        Ok(systems)
    }

    async fn query(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        env: &EvalEnvironment,
        raw: bool,
    ) -> Result<Observation, NodError> {
        let request = EvalRequest {
            source: source.clone(),
            surface_id: self.surface_id().to_string(),
            system: Some(system.clone()),
            query: query.clone(),
            env: env.clone(),
            raw,
            base_view: false,
        };
        if raw {
            return self.evaluation.execute(request).await;
        }
        if let Some(cache) = &self.cache {
            let key = EvalCacheKey::compute(
                self.surface_id(),
                Some(&system.name),
                &Self::source_digest(source),
                Some(&Self::lock_digest(&source.snapshot.source_path)),
                env,
                query,
            );
            if let Some(observation) = cache.get(&key).await? {
                return Ok(observation);
            }
            let observation = self.evaluation.execute(request).await?;
            cache.put(key, observation.clone()).await?;
            return Ok(observation);
        }
        self.evaluation.execute(request).await
    }

    async fn query_base_view(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        env: &EvalEnvironment,
        raw: bool,
    ) -> Result<Observation, NodError> {
        let request = EvalRequest {
            source: source.clone(),
            surface_id: self.surface_id().to_string(),
            system: Some(system.clone()),
            query: query.clone(),
            env: env.clone(),
            raw,
            base_view: true,
        };
        self.evaluation.execute(request).await
    }

    fn render(&self, intent_set: &IntentSet, system: &str) -> String {
        render_intent_set(intent_set, system)
    }

    fn render_frozen(&self, intent_set: &IntentSet, systems: &[String]) -> String {
        render_frozen_module(intent_set, systems)
    }

    fn canonical_loader_bytes(&self) -> Option<&'static str> {
        Some(super::loader::CANONICAL_LOADER_V2)
    }

    fn canonical_loader_bytes_for(&self, version: &str) -> Option<&'static str> {
        super::loader::canonical_loader_bytes_for(version)
    }

    fn anchor_guidance(&self, system: &SystemRef) -> String {
        let name =
            serde_json::to_string(&system.name).unwrap_or_else(|_| format!("\"{}\"", system.name));
        format!(
            "Add one anchor import per nixosSystem module list (a literal, a builder argument such as a hostname passed by a shared builder, or an attr name from genAttrs/mapAttrs; an output-level extendModules mapping also works, but a sibling reading an unwrapped let-bound config will not see intents): (import ./nod/loader.nix {{ system = {name}; }}). nod never inserts this anchor line; place it in the hand-written flake/module builder for `{}`.",
            system.name
        )
    }

    fn reserved_prefixes(&self) -> Vec<Vec<String>> {
        vec![vec!["nod".to_string(), "intents".to_string()]]
    }

    fn selector_label_prefixes(&self) -> Vec<Vec<String>> {
        vec![
            vec!["nod".to_string(), "tags".to_string()],
            vec!["nod".to_string(), "roles".to_string()],
            vec!["nod".to_string(), "node".to_string(), "roles".to_string()],
        ]
    }

    fn loader_file_detection(&self, source: &SourceState) -> LoaderFileDetection {
        match detect_loader_file(&source.snapshot.source_path) {
            LoaderFileState::Missing => LoaderFileDetection::Missing,
            LoaderFileState::Canonical { version, digest } => {
                LoaderFileDetection::Canonical { version, digest }
            }
            LoaderFileState::Modified { digest } => LoaderFileDetection::Modified { digest },
            LoaderFileState::Frozen { digest } => LoaderFileDetection::Frozen { digest },
        }
    }

    fn discovered_via(&self) -> String {
        "nixosConfigurations".to_string()
    }

    fn coverage_limitations(&self) -> Vec<String> {
        vec![
            "hidden_systems_not_discovered".to_string(),
            "home_manager_not_supported".to_string(),
            "nix_darwin_not_supported".to_string(),
            "non_flake_project_expression_not_supported".to_string(),
            "flake_outputs_not_supported".to_string(),
        ]
    }

    fn unsupported_surfaces(&self) -> Vec<String> {
        self.unsupported
            .lock()
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }
}
