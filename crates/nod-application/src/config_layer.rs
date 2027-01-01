//! Configuration-layer feature set and service binding (CFG-2).

use std::sync::Arc;

use nod_domain::config_intent::IntentSet;
use nod_domain::config_layer::{EvalLimits, RedactionRules};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::{
    EvidenceStorePort, IntentRepoPort, SourceFetchPort, SurfaceAdapterPort,
};
use nod_domain::ports::derivation_graph::DerivationGraphPort;

/// Feature token for the configuration layer.
pub const CONFIG_LAYER_FEATURE: &str = "config_layer";
/// Fixed greenfield layout v1 intents directory (CFG-3 A4).
pub const LAYOUT_V1_INTENTS_DIR: &str = "nod/intents";
/// Total proposal timeout in seconds (CFG-3).
pub const PROPOSE_TOTAL_TIMEOUT_SECS: u64 = 900;

/// Enabled feature set carried by [`crate::context::AppContext`] and
/// [`crate::operations::OperationsContext`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeatureSet {
    config_layer: bool,
}

impl FeatureSet {
    /// No features enabled (the default).
    pub fn none() -> Self {
        Self {
            config_layer: false,
        }
    }

    /// Builds a feature set from the `[config_layer] enabled` flag.
    pub fn from_config_layer(enabled: bool) -> Self {
        Self {
            config_layer: enabled,
        }
    }

    /// Enables the configuration-layer feature.
    pub fn with_config_layer() -> Self {
        Self { config_layer: true }
    }

    /// Whether a named feature is enabled.
    pub fn enabled(&self, feature: &str) -> bool {
        feature == CONFIG_LAYER_FEATURE && self.config_layer
    }

    /// Whether the configuration-layer surface is enabled.
    pub fn config_layer_enabled(&self) -> bool {
        self.config_layer
    }
}

/// Bound configuration-layer ports and limits.
#[derive(Clone)]
pub struct ConfigLayerService {
    /// Read-only source resolution.
    pub source_fetch: Arc<dyn SourceFetchPort>,
    /// Registered surface adapters (one in CFG-3).
    pub surfaces: Vec<Arc<dyn SurfaceAdapterPort>>,
    /// Configured relative intents-directory prefix.
    pub intents_dir: String,
    /// Evaluation bounds.
    pub limits: EvalLimits,
    /// Optional Git intent repository adapter (CFG-3 writes).
    pub intent_repo: Option<Arc<dyn IntentRepoPort>>,
    /// Optional evidence record cache adapter (CFG-4a B9).
    pub evidence_store: Option<Arc<dyn EvidenceStorePort>>,
    /// Optional local-store derivation graph reader (CFG-4c E9).
    pub derivation_graph: Option<Arc<dyn DerivationGraphPort>>,
    /// Fail-closed redaction/secret-scan rules for reports and intents.
    pub redaction: RedactionRules,
}

impl ConfigLayerService {
    /// Builds a service from its ports.
    pub fn new(
        source_fetch: Arc<dyn SourceFetchPort>,
        surfaces: Vec<Arc<dyn SurfaceAdapterPort>>,
        intents_dir: impl Into<String>,
        limits: EvalLimits,
    ) -> Self {
        Self {
            source_fetch,
            surfaces,
            intents_dir: intents_dir.into(),
            limits,
            intent_repo: None,
            evidence_store: None,
            derivation_graph: None,
            redaction: RedactionRules::default(),
        }
    }

    /// Binds the Git intent repository adapter.
    pub fn with_intent_repo(mut self, intent_repo: Arc<dyn IntentRepoPort>) -> Self {
        self.intent_repo = Some(intent_repo);
        self
    }

    /// Binds the evidence record cache adapter.
    pub fn with_evidence_store(mut self, evidence_store: Arc<dyn EvidenceStorePort>) -> Self {
        self.evidence_store = Some(evidence_store);
        self
    }

    /// Binds the local-store derivation graph reader (CFG-4c E9).
    pub fn with_derivation_graph(mut self, derivation_graph: Arc<dyn DerivationGraphPort>) -> Self {
        self.derivation_graph = Some(derivation_graph);
        self
    }

    /// The bound derivation graph reader, when configured.
    pub fn derivation_graph(&self) -> Option<Arc<dyn DerivationGraphPort>> {
        self.derivation_graph.clone()
    }

    /// Binds redaction/secret-scan rules.
    pub fn with_redaction_rules(mut self, redaction: RedactionRules) -> Self {
        self.redaction = redaction;
        self
    }

    /// The bound intent repository adapter, when configured.
    pub fn intent_repo(&self) -> Option<Arc<dyn IntentRepoPort>> {
        self.intent_repo.clone()
    }

    /// The bound evidence record cache adapter, when configured.
    pub fn evidence_store(&self) -> Option<Arc<dyn EvidenceStorePort>> {
        self.evidence_store.clone()
    }

    /// Redaction/secret-scan rules.
    pub fn redaction_rules(&self) -> &RedactionRules {
        &self.redaction
    }

    /// Reads and validates the full intent set from an evaluated snapshot.
    pub async fn read_intent_set(
        &self,
        source: &nod_domain::config_layer::SourceState,
    ) -> Result<IntentSet, NodError> {
        if let Some(intent_repo) = &self.intent_repo {
            intent_repo.read_intents(source).await
        } else {
            self.source_fetch.read_intent_set(source).await
        }
    }

    /// Selects the requested surface id, or the single registered adapter when
    /// omitted. Unsupported requested ids fail with `config.unsupported_surface`.
    pub fn select_surface(
        &self,
        requested: Option<&str>,
    ) -> Result<Arc<dyn SurfaceAdapterPort>, NodError> {
        match requested {
            Some(id) => {
                if let Some(adapter) = self
                    .surfaces
                    .iter()
                    .find(|adapter| adapter.surface_id() == id)
                {
                    Ok(adapter.clone())
                } else {
                    Err(NodError::config_layer(
                        "config.unsupported_surface",
                        format!("surface `{id}` is not implemented in CFG-2"),
                    ))
                }
            }
            None => {
                if self.surfaces.len() == 1 {
                    Ok(self.surfaces[0].clone())
                } else if self.surfaces.is_empty() {
                    Err(NodError::config_layer(
                        "config.unsupported_surface",
                        "no surface adapter is registered",
                    ))
                } else {
                    Err(NodError::config_layer(
                        "config.unsupported_surface",
                        "multiple surfaces are registered; choose one with --surface",
                    ))
                }
            }
        }
    }
}

use std::time::Duration;

use nod_domain::config_layer::{
    reason, CoverageSummary, HiddenSystems, ObservationSummary, ProofReason, RawDetail,
    SurfaceCapabilities,
};

/// Bounds one adapter call by the per-query limit and the operation deadline.
pub(crate) async fn bounded_query<T, F>(
    future: F,
    deadline: tokio::time::Instant,
    query_timeout_secs: u64,
) -> Result<T, NodError>
where
    F: std::future::Future<Output = Result<T, NodError>>,
{
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(NodError::config_layer(
            "config.evaluation_timeout",
            "operation deadline elapsed",
        ));
    }
    let remaining = deadline.saturating_duration_since(now);
    let limit = remaining.min(Duration::from_secs(query_timeout_secs.max(1)));
    match tokio::time::timeout(limit, future).await {
        Ok(result) => result,
        Err(_) => Err(NodError::config_layer(
            "config.evaluation_timeout",
            "query deadline elapsed",
        )),
    }
}

/// Maps a typed error to a stable proof reason without carrying raw Nix text.
pub(crate) fn reason_from_error(error: &NodError, fallback_code: &str) -> ProofReason {
    if let NodError::ConfigLayer { code, detail } = error {
        match code.as_str() {
            "config.evaluation_timeout" => ProofReason::new(reason::TIMEOUT),
            "config.impure" => ProofReason::new(reason::IMPURE),
            "config.ifd_unavailable" => ProofReason::new(reason::IFD_UNAVAILABLE),
            "config.evaluator_incompatible" => ProofReason::new(reason::EVALUATOR_INCOMPATIBLE),
            "config.query_unsupported" => ProofReason::with_detail(
                reason::EVALUATOR_INCOMPATIBLE,
                "typed query is not supported by the evaluator",
            ),
            "config.secret_redaction_failed" => ProofReason::new(reason::REDACTION_UNAVAILABLE),
            "config.evaluation_failed" => ProofReason::new(fallback_code),
            _ => {
                let _ = detail;
                ProofReason::new(fallback_code)
            }
        }
    } else {
        ProofReason::new(fallback_code)
    }
}

/// Builds coverage metadata from the selected surface adapter.
pub(crate) fn build_coverage(
    surface_id: &str,
    discovered_via: String,
    capabilities: SurfaceCapabilities,
    unsupported_surfaces: Vec<String>,
    mut limitations: Vec<String>,
) -> CoverageSummary {
    let hidden_systems = if capabilities.hidden_systems {
        HiddenSystems::ProjectExpression
    } else {
        HiddenSystems::NotDiscovered
    };
    if matches!(hidden_systems, HiddenSystems::NotDiscovered)
        && !limitations
            .iter()
            .any(|item| item == "hidden_systems_not_discovered")
    {
        limitations.push("hidden_systems_not_discovered".to_string());
    }
    limitations.sort();
    limitations.dedup();
    let mut unsupported = unsupported_surfaces;
    unsupported.sort();
    unsupported.dedup();
    CoverageSummary {
        surface_id: surface_id.to_string(),
        discovered_via,
        hidden_systems,
        unsupported_surfaces: unsupported,
        limitations,
    }
}

/// Sorts definitions strongest-first in an observation summary.
pub(crate) fn normalize_observation(observation: &mut ObservationSummary) {
    nod_domain::config_layer::sort_definitions(&mut observation.definitions);
}

/// Accumulates redacted raw detail chunks from adapter observations.
#[derive(Default)]
pub(crate) struct RawAccumulator {
    chunks: Vec<String>,
    redacted: bool,
    omitted_reason: Option<String>,
}

impl RawAccumulator {
    /// Adds an optional raw detail.
    pub fn push(&mut self, raw: Option<RawDetail>) {
        let Some(raw) = raw else {
            return;
        };
        if raw.redacted {
            self.redacted = true;
        }
        if let Some(reason) = raw.omitted_reason {
            if self.chunks.is_empty() {
                self.omitted_reason = Some(reason);
            }
            return;
        }
        if !raw.text.is_empty() {
            self.chunks.push(raw.text);
        }
    }

    /// Builds a bounded merged raw detail.
    pub fn finish(self, cap_bytes: usize) -> Option<RawDetail> {
        if self.chunks.is_empty() {
            return self.omitted_reason.map(|reason| RawDetail {
                text: String::new(),
                redacted: true,
                truncated: false,
                omitted_reason: Some(reason),
            });
        }
        let joined = self.chunks.join("\n");
        let (text, truncated) = truncate_tail(&joined, cap_bytes.max(1));
        Some(RawDetail {
            text,
            redacted: self.redacted,
            truncated,
            omitted_reason: None,
        })
    }
}

/// Truncates text to its tail at a UTF-8 boundary.
pub(crate) fn truncate_tail(text: &str, cap: usize) -> (String, bool) {
    if text.len() <= cap {
        return (text.to_string(), false);
    }
    let mut start = text.len() - cap;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), true)
}
