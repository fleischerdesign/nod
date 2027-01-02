//! Shared CFG-4a application helpers: anchor coverage, closure queries,
//! loader summaries and config-layer API errors. All I/O stays behind ports.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use tokio::time::Instant;

use crate::config_layer::{bounded_query, reason_from_error, ConfigLayerService};
use crate::contract::ApiError;
use crate::governance::PolicyPermit;
use crate::operations::{discover_hosts, OperationsContext};
use crate::selection::TargetSelection;
use nod_domain::config_drv_diff::{
    diff_derivations, DerivationGraphBounds, SystemDerivationDiff, MAX_DERIVATIONS_VISITED,
    MAX_DRV_BYTES,
};
use nod_domain::config_intent::{IntentDocument, IntentScope, IntentSet, LoaderSummary, Selector};
use nod_domain::config_layer::{
    reason, EvalEnvironment, LoaderFileDetection, Observation, OptionPath, ProofReason,
    RedactionRules, SourceState, SurfaceQuery, SystemClosureObservation, SystemRef,
};
use nod_domain::config_workspace::{anchor_coverage, AnchorCoverage, AnchorState, AnchorStatus};
use nod_domain::errors::NodError;
use nod_domain::governance::{ConfigPolicySubject, PolicyHost};
use nod_domain::host::HostEntity;
use nod_domain::ports::config_layer::SurfaceAdapterPort;

pub(crate) fn subject_unavailable(detail: impl std::fmt::Display) -> ApiError {
    ApiError::from(NodError::config_layer(
        "config.policy_subject_unavailable",
        format!("cannot derive policy subject: {detail}"),
    ))
}

/// Refuses `require_approval` for config operations that consume no approval.
pub(crate) fn reject_config_approval(
    permit: &PolicyPermit,
    capability: &str,
) -> Result<(), ApiError> {
    if permit.requires_approval {
        return Err(ApiError::policy_approval_required(format!(
            "capability '{capability}' requires an approval, which config operations do not consume"
        )));
    }
    Ok(())
}

/// Resolves one scope's system names for a policy subject.
///
/// Stored intents already carry resolved `scope.systems`; proposed selector
/// scopes are resolved against the host inventory before evaluation.
pub(crate) fn resolve_scope_subject_systems(
    scope: &IntentScope,
    inventory: Option<&[HostEntity]>,
    systems: &mut BTreeSet<String>,
) -> Result<(), ApiError> {
    let Some(selector) = &scope.selector else {
        systems.extend(scope.systems.iter().cloned());
        return Ok(());
    };
    let systems_resolved = resolve_selector_subject_systems(selector, inventory)?;
    systems.extend(systems_resolved);
    Ok(())
}

/// Resolves a stored or proposed selector against the host inventory.
pub(crate) fn resolve_selector_subject_systems(
    selector: &Selector,
    inventory: Option<&[HostEntity]>,
) -> Result<Vec<String>, ApiError> {
    let Some(inventory) = inventory else {
        return Err(NodError::config_layer(
            "config.selector_inventory_unavailable",
            "fleet inventory is unavailable for selector resolution",
        )
        .into());
    };
    let selected = TargetSelection::select(
        inventory.to_vec(),
        None,
        selector.tag.as_deref(),
        selector.role.as_deref(),
        selector.all,
        "",
    );
    let mut resolved: Vec<String> = selected.into_iter().map(|host| host.name).collect();
    resolved.sort();
    resolved.dedup();
    if resolved.is_empty() {
        return Err(NodError::config_layer(
            "config.selector_empty",
            "selector resolved to no in-scope systems",
        )
        .into());
    }
    Ok(resolved)
}

/// Collects path and systems from a proposed document scope.
pub(crate) fn collect_proposed_document_subject(
    document: &IntentDocument,
    inventory: Option<&[HostEntity]>,
    systems: &mut BTreeSet<String>,
    paths: &mut BTreeSet<OptionPath>,
) -> Result<(), ApiError> {
    resolve_scope_subject_systems(&document.scope, inventory, systems)?;
    if let Some(path) = &document.path {
        paths.insert(path.clone());
    }
    Ok(())
}

/// Collects path and resolved systems from a stored intent document.
pub(crate) fn collect_stored_document_subject(
    document: &IntentDocument,
    systems: &mut BTreeSet<String>,
    paths: &mut BTreeSet<OptionPath>,
) {
    systems.extend(document.scope.systems.iter().cloned());
    if let Some(path) = &document.path {
        paths.insert(path.clone());
    }
}

/// Builds a bounded policy subject from resolved names and the inventory.
///
/// Every subject system must be present in the discovered inventory: missing
/// names fail closed instead of inventing empty tags/roles.
pub(crate) fn policy_subject_with_inventory(
    surface: &str,
    systems: BTreeSet<String>,
    paths: BTreeSet<OptionPath>,
    inventory: &[HostEntity],
) -> Result<ConfigPolicySubject, ApiError> {
    let mut hosts = Vec::with_capacity(systems.len());
    let mut missing = Vec::new();
    for name in &systems {
        match inventory.iter().find(|host| host.name == *name) {
            Some(host) => hosts.push(PolicyHost::from_host(host)),
            None => missing.push(name.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(subject_unavailable(format!(
            "subject system(s) missing from host inventory: {}",
            missing.join(", ")
        )));
    }
    ConfigPolicySubject::new(surface, hosts, paths).map_err(ApiError::from)
}

/// Discovers host inventory for a policy subject (fail closed on error).
pub(crate) async fn policy_subject_inventory(
    ctx: &OperationsContext,
) -> Result<Vec<HostEntity>, ApiError> {
    discover_hosts(ctx)
        .await
        .map_err(|error| subject_unavailable(format!("host inventory failed: {error}")))
}

/// Builds a policy subject from stored documents and the operation inventory.
pub(crate) fn policy_subject_from_stored_documents<'a>(
    surface: &str,
    documents: impl IntoIterator<Item = &'a IntentDocument>,
    inventory: &[HostEntity],
) -> Result<ConfigPolicySubject, ApiError> {
    let mut paths = BTreeSet::new();
    let mut systems = BTreeSet::new();
    for document in documents {
        collect_stored_document_subject(document, &mut systems, &mut paths);
    }
    policy_subject_with_inventory(surface, systems, paths, inventory)
}

/// Reads the current working-tree intent set for subject derivation.
pub(crate) async fn load_subject_intent_set(
    service: &ConfigLayerService,
    repo: &Path,
) -> Result<IntentSet, ApiError> {
    let source = service
        .source_fetch
        .working_tree_source(repo)
        .await
        .map_err(|error| subject_unavailable(format!("working tree unavailable: {error}")))?;
    service
        .read_intent_set(&source)
        .await
        .map_err(|error| subject_unavailable(format!("intents unreadable: {error}")))
}

/// Maximum bytes of the redacted canonical audit detail (A6).
pub(crate) const MAX_COMMIT_AUDIT_DETAIL_BYTES: usize = 4096;
/// Maximum systems/paths listed in the audit detail (A6).
pub(crate) const MAX_COMMIT_AUDIT_LIST_ITEMS: usize = 64;

/// Inputs for the bounded config-commit audit detail.
#[derive(Clone)]
pub(crate) struct CommitAuditDetail {
    /// Proposal digest bound to the commit.
    pub proposal_digest: String,
    /// Intent-set digest.
    pub intent_set_digest: String,
    /// Lock digest.
    pub lock_digest: String,
    /// Loader digest.
    pub loader_digest: String,
    /// Evaluator environment digest.
    pub environment_digest: String,
    /// Surface id.
    pub surface: String,
    /// Subject system names (already sorted).
    pub systems: Vec<String>,
    /// Subject option paths as `display_dotted` (already sorted).
    pub paths: Vec<String>,
}

fn redacted_scalar(redaction: &RedactionRules, value: &str) -> (String, bool) {
    let (redacted, _) = redaction.redact_text(value);
    let redacted = redacted.replace('\n', " ");
    if redacted.len() <= 256 {
        return (redacted, false);
    }
    let mut end = 256;
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    (redacted[..end].to_string(), true)
}

/// Builds the bounded, redacted canonical JSON detail for a config-commit
/// audit entry (≤4 KiB).
pub(crate) fn commit_audit_detail(
    redaction: &RedactionRules,
    detail: &CommitAuditDetail,
) -> String {
    let mut truncated = false;
    let mut take = |value: String| -> (String, bool) {
        let (value, cut) = redacted_scalar(redaction, &value);
        truncated |= cut;
        (value, cut)
    };
    let (proposal_digest, _) = take(detail.proposal_digest.clone());
    let (intent_set_digest, _) = take(detail.intent_set_digest.clone());
    let (lock_digest, _) = take(detail.lock_digest.clone());
    let (loader_digest, _) = take(detail.loader_digest.clone());
    let (environment_digest, _) = take(detail.environment_digest.clone());
    let (surface, _) = take(detail.surface.clone());
    if detail.systems.len() > MAX_COMMIT_AUDIT_LIST_ITEMS
        || detail.paths.len() > MAX_COMMIT_AUDIT_LIST_ITEMS
    {
        truncated = true;
    }
    let mut systems: Vec<String> = detail
        .systems
        .iter()
        .take(MAX_COMMIT_AUDIT_LIST_ITEMS)
        .map(|value| redacted_scalar(redaction, value).0)
        .collect();
    let mut paths: Vec<String> = detail
        .paths
        .iter()
        .take(MAX_COMMIT_AUDIT_LIST_ITEMS)
        .map(|value| redacted_scalar(redaction, value).0)
        .collect();
    let encode = |truncated: bool, systems: &[String], paths: &[String]| -> String {
        let value = json!({
            "proposal_digest": proposal_digest,
            "intent_set_digest": intent_set_digest,
            "lock_digest": lock_digest,
            "loader_digest": loader_digest,
            "environment_digest": environment_digest,
            "surface": surface,
            "systems": systems,
            "paths": paths,
            "truncated": truncated,
        });
        nod_domain::canonical::canonical_json(&value)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default()
    };
    let mut encoded = encode(truncated, &systems, &paths);
    while encoded.len() > MAX_COMMIT_AUDIT_DETAIL_BYTES {
        truncated = true;
        if !paths.is_empty() {
            paths.pop();
        } else if !systems.is_empty() {
            systems.pop();
        } else {
            // Scalars are already capped so this is unreachable in practice;
            // keep the value bounded regardless.
            encoded.truncate(MAX_COMMIT_AUDIT_DETAIL_BYTES);
            break;
        }
        encoded = encode(truncated, &systems, &paths);
    }
    encoded
}

/// Inputs for the bounded governed-apply audit detail (CFG-5b-1 F4).
#[derive(Clone)]
pub(crate) struct ApplyAuditDetail {
    /// Gate record digest from the plan binding.
    pub gate_digest: String,
    /// GitOps plan hash the approval bound.
    pub plan_hash: String,
    /// Base revision from the plan binding.
    pub base_revision: String,
    /// Gate revision commit.
    pub revision: String,
    /// Revision intent-set digest.
    pub intent_set_digest: String,
    /// Changed intent ids (already sorted).
    pub changed_ids: Vec<String>,
    /// Subject surface id.
    pub surface: String,
    /// Subject system names (already sorted).
    pub systems: Vec<String>,
    /// Subject option paths as `display_dotted` (already sorted).
    pub paths: Vec<String>,
    /// `delta` or `revision_full`.
    pub subject_basis: String,
}

/// Builds the bounded, redacted canonical JSON detail for a governed
/// `deploy_apply` audit entry (≤4 KiB).
pub(crate) fn apply_audit_detail(redaction: &RedactionRules, detail: &ApplyAuditDetail) -> String {
    let mut truncated = false;
    let mut take_vec = |values: &[String]| -> Vec<String> {
        if values.len() > MAX_COMMIT_AUDIT_LIST_ITEMS {
            truncated = true;
        }
        values
            .iter()
            .take(MAX_COMMIT_AUDIT_LIST_ITEMS)
            .map(|value| redacted_scalar(redaction, value).0)
            .collect()
    };
    let (gate_digest, _) = redacted_scalar(redaction, &detail.gate_digest);
    let (plan_hash, _) = redacted_scalar(redaction, &detail.plan_hash);
    let (base_revision, _) = redacted_scalar(redaction, &detail.base_revision);
    let (revision, _) = redacted_scalar(redaction, &detail.revision);
    let (intent_set_digest, _) = redacted_scalar(redaction, &detail.intent_set_digest);
    let (surface, _) = redacted_scalar(redaction, &detail.surface);
    let (subject_basis, _) = redacted_scalar(redaction, &detail.subject_basis);
    let mut changed_ids = take_vec(&detail.changed_ids);
    let mut systems = take_vec(&detail.systems);
    let mut paths = take_vec(&detail.paths);
    let encode =
        |truncated: bool, changed_ids: &[String], systems: &[String], paths: &[String]| -> String {
            let value = json!({
                "gate_digest": gate_digest,
                "plan_hash": plan_hash,
                "base_revision": base_revision,
                "revision": revision,
                "intent_set_digest": intent_set_digest,
                "changed_ids": changed_ids,
                "surface": surface,
                "systems": systems,
                "paths": paths,
                "subject_basis": subject_basis,
                "truncated": truncated,
            });
            nod_domain::canonical::canonical_json(&value)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default()
        };
    let mut encoded = encode(truncated, &changed_ids, &systems, &paths);
    while encoded.len() > MAX_COMMIT_AUDIT_DETAIL_BYTES {
        truncated = true;
        if !paths.is_empty() {
            paths.pop();
        } else if !systems.is_empty() {
            systems.pop();
        } else if !changed_ids.is_empty() {
            changed_ids.pop();
        } else {
            encoded.truncate(MAX_COMMIT_AUDIT_DETAIL_BYTES);
            break;
        }
        encoded = encode(truncated, &changed_ids, &systems, &paths);
    }
    encoded
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(systems: Vec<String>, paths: Vec<String>) -> CommitAuditDetail {
        CommitAuditDetail {
            proposal_digest: "a".repeat(64),
            intent_set_digest: "b".repeat(64),
            lock_digest: "lock".into(),
            loader_digest: "loader".into(),
            environment_digest: "env".into(),
            surface: "nixos".into(),
            systems,
            paths,
        }
    }

    #[test]
    fn commit_audit_detail_is_bounded_canonical_and_redacted() {
        let redaction = RedactionRules::default();
        let short = commit_audit_detail(
            &redaction,
            &detail(vec!["alpha".into()], vec!["services.nginx.enable".into()]),
        );
        let parsed: serde_json::Value = serde_json::from_str(&short).unwrap();
        assert_eq!(parsed["truncated"], false);
        assert_eq!(
            short.as_bytes().to_vec(),
            nod_domain::canonical::canonical_json(&parsed).unwrap()
        );

        let paths: Vec<String> = (0..100)
            .map(|index| format!("services.\"svc-{index}-{}\"", "x".repeat(200)))
            .collect();
        let bounded = commit_audit_detail(
            &redaction,
            &detail(vec!["password=hunter2".into(), "alpha".into()], paths),
        );
        assert!(bounded.len() <= MAX_COMMIT_AUDIT_DETAIL_BYTES);
        let parsed: serde_json::Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(parsed["truncated"], true);
        assert!(parsed["systems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "[REDACTED]"));
        assert!(parsed["paths"].as_array().unwrap().len() <= MAX_COMMIT_AUDIT_LIST_ITEMS);
        assert_eq!(
            bounded.as_bytes().to_vec(),
            nod_domain::canonical::canonical_json(&parsed).unwrap()
        );
    }

    #[test]
    fn subject_builder_fails_closed_when_inventory_lacks_a_system() {
        let mut systems = BTreeSet::new();
        systems.insert("alpha".to_string());
        let inventory = vec![HostEntity::new("alpha", "alpha", true)];
        let subject =
            policy_subject_with_inventory("nixos", systems.clone(), BTreeSet::new(), &inventory)
                .unwrap();
        assert_eq!(subject.systems.len(), 1);
        assert_eq!(subject.systems[0].name, "alpha");

        let error =
            policy_subject_with_inventory("nixos", systems, BTreeSet::new(), &[]).unwrap_err();
        assert_eq!(error.body.code, "config.policy_subject_unavailable");
        assert!(error.body.message.contains("alpha"));
    }

    #[test]
    fn apply_audit_detail_is_bounded_canonical_and_redacted() {
        let redaction = RedactionRules::default();
        let short = ApplyAuditDetail {
            gate_digest: "a".repeat(64),
            plan_hash: "sha256:plan".into(),
            base_revision: "base".into(),
            revision: "rev".into(),
            intent_set_digest: "b".repeat(64),
            changed_ids: vec!["boot".into()],
            surface: "nixos".into(),
            systems: vec!["alpha".into()],
            paths: vec!["boot.loader".into()],
            subject_basis: "delta".into(),
        };
        let rendered = apply_audit_detail(&redaction, &short);
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["truncated"], false);
        assert_eq!(parsed["subject_basis"], "delta");
        assert_eq!(parsed["paths"], serde_json::json!(["boot.loader"]));
        assert_eq!(
            rendered.as_bytes().to_vec(),
            nod_domain::canonical::canonical_json(&parsed).unwrap()
        );

        let many_ids: Vec<String> = (0..100).map(|index| format!("id-{index}")).collect();
        let long_paths: Vec<String> = (0..100)
            .map(|index| format!("services.\"svc-{index}-{}\"", "x".repeat(200)))
            .collect();
        let large = ApplyAuditDetail {
            changed_ids: many_ids,
            systems: vec!["password=hunter2".into(), "alpha".into()],
            paths: long_paths,
            ..short
        };
        let rendered = apply_audit_detail(&redaction, &large);
        assert!(rendered.len() <= MAX_COMMIT_AUDIT_DETAIL_BYTES);
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["truncated"], true);
        assert!(parsed["systems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "[REDACTED]"));
        assert!(parsed["paths"].as_array().unwrap().len() <= MAX_COMMIT_AUDIT_LIST_ITEMS);
        assert!(parsed["changed_ids"].as_array().unwrap().len() <= MAX_COMMIT_AUDIT_LIST_ITEMS);
        assert_eq!(
            rendered.as_bytes().to_vec(),
            nod_domain::canonical::canonical_json(&parsed).unwrap()
        );
    }
}
