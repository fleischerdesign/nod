//! Shared CFG-4a application helpers: anchor coverage, closure queries,
//! loader summaries and config-layer API errors. All I/O stays behind ports.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::json;
use tokio::time::Instant;

use crate::config_layer::{bounded_query, reason_from_error, ConfigLayerService};
use crate::contract::ApiError;
use nod_domain::config_drv_diff::{
    diff_derivations, DerivationGraphBounds, SystemDerivationDiff, MAX_DERIVATIONS_VISITED,
    MAX_DRV_BYTES,
};
use nod_domain::config_intent::LoaderSummary;
use nod_domain::config_layer::{
    reason, EvalEnvironment, LoaderFileDetection, Observation, ProofReason, SourceState,
    SurfaceQuery, SystemClosureObservation, SystemRef,
};
use nod_domain::config_workspace::{anchor_coverage, AnchorCoverage, AnchorState, AnchorStatus};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::SurfaceAdapterPort;

/// Loader summary derived from file detection.
pub(crate) fn loader_summary_from_detection(detection: &LoaderFileDetection) -> LoaderSummary {
    match detection {
        LoaderFileDetection::Canonical { version, digest } => LoaderSummary {
            version: Some(version.clone()),
            digest: Some(digest.clone()),
        },
        LoaderFileDetection::Modified { digest } | LoaderFileDetection::Frozen { digest } => {
            LoaderSummary {
                version: None,
                digest: Some(digest.clone()),
            }
        }
        LoaderFileDetection::Missing | LoaderFileDetection::Unknown => LoaderSummary {
            version: None,
            digest: None,
        },
    }
}

/// Result of evaluating anchor coverage on one source.
pub(crate) struct AnchorReport {
    /// Per-system anchor statuses (sorted by system name).
    pub statuses: Vec<AnchorStatus>,
    /// Derived repository coverage.
    pub coverage: AnchorCoverage,
}

impl AnchorReport {
    /// Detail string listing every system and state.
    pub fn detail(&self) -> String {
        let systems = self
            .statuses
            .iter()
            .map(|status| format!("{}={}", status.system, status.state.token()))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "anchor coverage is {} (requires complete): {systems}",
            coverage_token(self.coverage)
        )
    }

    /// Structured details for `config.anchor_incomplete`.
    pub fn details(&self) -> serde_json::Value {
        json!({
            "coverage": coverage_token(self.coverage),
            "systems": self.statuses.iter().map(|status| json!({
                "system": status.system,
                "state": status.state.token(),
            })).collect::<Vec<_>>(),
        })
    }
}

/// Stable coverage token.
pub(crate) fn coverage_token(coverage: AnchorCoverage) -> &'static str {
    match coverage {
        AnchorCoverage::Unanchored => "unanchored",
        AnchorCoverage::Partial => "partial",
        AnchorCoverage::Complete => "complete",
    }
}

/// Evaluates anchor coverage on a source (B3/B4). Loader validity comes only
/// from evaluation: `LoaderInfo` present, version "1", canonical digest,
/// matching system name and base-view marker `[]`.
pub(crate) async fn anchor_coverage_for(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    source: &SourceState,
    systems: &[SystemRef],
    env: &EvalEnvironment,
    deadline: Instant,
) -> Result<AnchorReport, ApiError> {
    let detection = surface.loader_file_detection(source);
    let mut sorted = systems.to_vec();
    sorted.sort_by(|left, right| left.name.cmp(&right.name));
    let mut statuses = Vec::with_capacity(sorted.len());
    for system in &sorted {
        let state =
            anchor_state_for(service, surface, source, system, env, deadline, &detection).await?;
        statuses.push(AnchorStatus {
            system: system.name.clone(),
            state,
        });
    }
    let coverage = anchor_coverage(&statuses);
    Ok(AnchorReport { statuses, coverage })
}

async fn anchor_state_for(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    source: &SourceState,
    system: &SystemRef,
    env: &EvalEnvironment,
    deadline: Instant,
    detection: &LoaderFileDetection,
) -> Result<AnchorState, ApiError> {
    let loader_info = match bounded_query(
        surface.query(source, system, &SurfaceQuery::LoaderInfo, env, false),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await
    {
        Ok(Observation::LoaderInfo(info)) => info,
        Ok(_) => {
            return Ok(AnchorState::Unevaluated {
                reason: ProofReason::new(reason::MARKER_INVALID),
            })
        }
        Err(error) => {
            return Ok(AnchorState::Unevaluated {
                reason: reason_from_error(&error, reason::CANDIDATE_EVALUATION_FAILED),
            })
        }
    };
    match detection {
        LoaderFileDetection::Frozen { .. } | LoaderFileDetection::Modified { .. } => {
            return Ok(AnchorState::LoaderModified)
        }
        LoaderFileDetection::Missing => {
            if loader_info.present {
                return Ok(AnchorState::LoaderModified);
            }
            return Ok(AnchorState::Missing);
        }
        LoaderFileDetection::Unknown | LoaderFileDetection::Canonical { .. } => {}
    }
    if !loader_info.present {
        return Ok(AnchorState::Missing);
    }
    if loader_info.system.as_deref() != Some(system.name.as_str()) {
        return Ok(AnchorState::SystemMismatch {
            anchor_system: loader_info.system.clone(),
        });
    }
    let canonical = match detection {
        LoaderFileDetection::Canonical { version, digest } => {
            Some((version.as_str(), digest.as_str()))
        }
        _ => None,
    };
    let version_ok = matches!(loader_info.version.as_deref(), Some("1") | Some("2"));
    let version_matches =
        canonical.is_some_and(|(version, _)| loader_info.version.as_deref() == Some(version));
    if !version_ok
        || !loader_info.digest_matches
        || canonical.is_some_and(|(_, digest)| loader_info.digest.as_deref() != Some(digest))
        || !version_matches
    {
        return Ok(AnchorState::LoaderModified);
    }
    let marker = match bounded_query(
        surface.query_base_view(source, system, &SurfaceQuery::Marker, env, false),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await
    {
        Ok(Observation::Marker(marker)) => marker,
        Ok(_) => return Ok(AnchorState::LoaderModified),
        Err(error) => {
            return Ok(AnchorState::Unevaluated {
                reason: reason_from_error(&error, reason::MARKER_MISMATCH),
            })
        }
    };
    if marker.present && marker.ids.is_empty() {
        Ok(AnchorState::Anchored)
    } else {
        Ok(AnchorState::LoaderModified)
    }
}

/// Returns `config.anchor_incomplete` with the per-system list when coverage
/// is not complete.
pub(crate) fn ensure_complete(report: &AnchorReport) -> Result<(), ApiError> {
    if report.coverage == AnchorCoverage::Complete {
        Ok(())
    } else {
        Err(ApiError::from(NodError::config_layer(
            "config.anchor_incomplete",
            report.detail(),
        ))
        .with_details(report.details()))
    }
}

/// Discovers systems and the evaluator environment on a source.
pub(crate) async fn discover_with_env(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    source: &SourceState,
    deadline: Instant,
) -> Result<(EvalEnvironment, Vec<SystemRef>), ApiError> {
    let env = bounded_query(
        surface.eval_environment(source),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    let systems = bounded_query(
        surface.discover_systems(source, &env),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    if systems.is_empty() {
        return Err(NodError::config_layer(
            "config.no_systems",
            "no systems were discovered on the selected surface",
        )
        .into());
    }
    Ok((env, systems))
}

/// Evaluates a toplevel closure observation (optionally base view).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn query_closure(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    env: &EvalEnvironment,
    base_view: bool,
    include_assertions: bool,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<SystemClosureObservation, ProofReason> {
    let query = SurfaceQuery::SystemClosure { include_assertions };
    let future = if base_view {
        surface.query_base_view(source, system, &query, env, false)
    } else {
        surface.query(source, system, &query, env, false)
    };
    match bounded_query(future, deadline, timeout_secs).await {
        Ok(Observation::Closure(observation)) => Ok(observation),
        Ok(_) => Err(ProofReason::new(reason::CLOSURE_EVALUATION_FAILED)),
        Err(error) => Err(reason_from_error(&error, reason::CLOSURE_EVALUATION_FAILED)),
    }
}

/// Sorted unique system names.
pub(crate) fn system_names(systems: &[SystemRef]) -> Vec<String> {
    let names: BTreeSet<String> = systems.iter().map(|system| system.name.clone()).collect();
    names.into_iter().collect()
}

/// Lowercase SHA-256 hex digest of bytes.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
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

/// Resolves the canonical loader detection on a source and maps the frozen
/// layout state to `config.layout_frozen`.
pub(crate) fn ensure_not_frozen(
    surface: &Arc<dyn SurfaceAdapterPort>,
    source: &SourceState,
) -> Result<LoaderFileDetection, ApiError> {
    let detection = surface.loader_file_detection(source);
    if matches!(detection, LoaderFileDetection::Frozen { .. }) {
        return Err(NodError::config_layer(
            "config.layout_frozen",
            "layout is frozen (hand-owned frozen module); nod config writes are refused",
        )
        .into());
    }
    Ok(detection)
}

/// Computes per-system derivation-graph attribution inside the operation
/// deadline and closure timeout (CFG-4c E9). Callers receive redacted root
/// causes only; unreadable stores and bound stops become typed `Unprovable`
/// reasons.
pub(crate) async fn derivation_diff_for(
    service: &ConfigLayerService,
    base_drv: Option<&str>,
    candidate_drv: Option<&str>,
    base_source: Option<&SourceState>,
    candidate_source: Option<&SourceState>,
    deadline: Instant,
    timeout_secs: u64,
) -> SystemDerivationDiff {
    let unprovable = |code: &str| SystemDerivationDiff::Unprovable {
        reason: ProofReason::new(code),
    };
    let (Some(base), Some(candidate)) = (base_drv, candidate_drv) else {
        return unprovable(reason::DERIVATION_UNAVAILABLE);
    };
    if base.is_empty() || candidate.is_empty() {
        return unprovable(reason::DERIVATION_UNAVAILABLE);
    }
    if base == candidate {
        return SystemDerivationDiff::Equal;
    }
    let Some(port) = service.derivation_graph() else {
        return unprovable(reason::DERIVATION_UNAVAILABLE);
    };
    let now = Instant::now();
    if now >= deadline {
        return unprovable(reason::DERIVATION_DIFF_BOUND_EXCEEDED);
    }
    let remaining = deadline.saturating_duration_since(now);
    let budget = remaining.min(std::time::Duration::from_secs(timeout_secs.max(1)));
    if budget.is_zero() {
        return unprovable(reason::DERIVATION_DIFF_BOUND_EXCEEDED);
    }
    let bounds = DerivationGraphBounds {
        max_derivations: MAX_DERIVATIONS_VISITED,
        max_drv_bytes: MAX_DRV_BYTES,
        timeout_secs: budget.as_secs().max(1),
    };
    let paths = vec![base.to_string(), candidate.to_string()];
    let graph = match tokio::time::timeout(budget, port.read(&paths, &bounds)).await {
        Ok(Ok(graph)) => graph,
        Ok(Err(error)) => {
            let code = match &error {
                nod_domain::errors::NodError::ConfigLayer { code, .. }
                    if code == "config.derivation_diff_bound_exceeded" =>
                {
                    reason::DERIVATION_DIFF_BOUND_EXCEEDED
                }
                _ => reason::DERIVATION_UNAVAILABLE,
            };
            return unprovable(code);
        }
        Err(_) => return unprovable(reason::DERIVATION_DIFF_BOUND_EXCEEDED),
    };
    if graph.truncated {
        return unprovable(reason::DERIVATION_DIFF_BOUND_EXCEEDED);
    }
    let base_path = base_source
        .map(|source| source.snapshot.source_path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let candidate_path = candidate_source
        .map(|source| source.snapshot.source_path.to_string_lossy().into_owned())
        .unwrap_or_default();
    diff_derivations(base, candidate, &graph, &base_path, &candidate_path)
}
