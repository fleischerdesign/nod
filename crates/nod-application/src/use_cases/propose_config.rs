//! `config_propose` use case: greenfield intent compiler state machine
//! (spec §18 A13/A14/A17/A21).
//!
//! Requested -> L0 static -> Locked -> P -> Admissible -> Written -> Q ->
//! Gate -> Kept | Reverted (-> Refused).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, build_coverage, ConfigLayerService, LAYOUT_V1_INTENTS_DIR,
    PROPOSE_TOTAL_TIMEOUT_SECS,
};
use crate::contract::ApiError;
use crate::selection::TargetSelection;
use crate::use_cases::check_config::{self, CheckRequest};
use crate::use_cases::config_brings::{
    apply_alternative_comparisons, preference_from_observations, prefetch_target_observations,
};
use crate::use_cases::config_support::{
    anchor_coverage_for, derivation_diff_for, ensure_complete, query_closure,
};
use nod_domain::config_drv_diff::SystemDerivationDiff;
use nod_domain::config_intent::{
    apply_changes, base_digest, derive_id_v2, document_digest, environment_digest,
    expected_markers, intent_set_digest, is_reserved_path, required_schema_version,
    snapshot_remove, validate_document, validate_selector, write_gate_with_extras,
    AdmissibilityObservation, Collection, ExclusionFallout, Freeze, GateDecision, GateExtras,
    IndexSummary, IntentChange, IntentDocument, IntentId, IntentOp, IntentScope, IntentSet,
    IntentValue, LoaderSummary, ModuleKind, PreviewSummary, ProposalDigest, ProposalDigestInput,
    ProposeChangeReport, ProposeOutcome, ProposeReport, Selector, SelectorResolution, WriteReceipt,
    INTENT_SCHEMA_V2,
};
use nod_domain::config_layer::{
    reason, BaseViewSummary, CheckDepth, CheckReport, CheckStatus, DefinitionOwner,
    EvalEnvironment, LoaderFileDetection, Observation, OptionPath, ProofLevels, ProofResult,
    SourceState, SurfaceQuery, SystemRef, ValueRepr,
};
use nod_domain::config_workspace::{
    committable, invert_commit, EvidenceRecord, EvidenceSummary, EVIDENCE_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::ports::config_layer::IntentRepoPort;
use nod_domain::time::now;

/// One requested change in a proposal (CFG-3/4a/4b).
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ProposeChange {
    /// Create/update an intent document; `freeze_ack` records `--freeze`.
    Upsert {
        /// Prepared document (commands may still have unresolved selector systems).
        document: IntentDocument,
        /// Whether the caller explicitly acknowledged a collection override.
        freeze_ack: bool,
    },
    /// Delete an existing intent document by id.
    Retract(IntentId),
    /// Remove list elements or attrset keys from the base (C14).
    Remove(RemoveChange),
    /// Adopt a hand-owned effective value as a set intent (CFG-4c E4).
    Adopt {
        /// Target option path.
        path: OptionPath,
        /// Scope (systems and/or selector).
        scope: IntentScope,
    },
}

impl From<IntentChange> for ProposeChange {
    fn from(change: IntentChange) -> Self {
        match change {
            IntentChange::Upsert(document) => {
                let freeze_ack = document.freeze.is_some();
                ProposeChange::Upsert {
                    document,
                    freeze_ack,
                }
            }
            IntentChange::Retract(id) => ProposeChange::Retract(id),
        }
    }
}

/// Requested snapshot removal (C14).
#[derive(Debug, Clone, PartialEq)]
pub struct RemoveChange {
    /// Target option path.
    pub path: nod_domain::config_layer::OptionPath,
    /// Scope (systems and/or selector); resolved by the use case.
    pub scope: IntentScope,
    /// List elements to remove (JSON-equal, all occurrences).
    pub elements: Option<Vec<serde_json::Value>>,
    /// Attrset keys to remove.
    pub keys: Option<Vec<String>>,
    /// Optional explicit intent id.
    pub id: Option<IntentId>,
}

/// Request for `config_propose`.
pub struct ProposeRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Domain changes built from the strict DTO.
    pub changes: Vec<ProposeChange>,
    /// Prove and restore instead of keeping the staged change.
    pub dry_run: bool,
    /// Requested surface id (omitted selects the single registered adapter).
    pub surface: Option<String>,
    /// CFG-4a: commit revision to undo instead of explicit changes (B11).
    pub undo: Option<String>,
    /// Human reason for the proposal (used in evidence/commit body).
    pub reason: String,
    /// Actor label (used in evidence).
    pub actor: String,
    /// CFG-4b: re-resolve selectors and recompute remove snapshots (C18).
    pub refresh: Vec<IntentId>,
    /// CFG-4b: fleet inventory for selector resolution (C16).
    pub inventory: Option<Vec<nod_domain::host::HostEntity>>,
    /// CFG-4b: confirm non-empty exclusion fallout (C11).
    pub confirm_fallout: bool,
    /// CFG-4d: include in-scope brings in the proposal check.
    pub brings: bool,
    /// CFG-4d: opt-in alternative comparison (requires brings).
    pub compare_alternatives: bool,
}

async fn restore_receipt(
    repo_port: &Arc<dyn IntentRepoPort>,
    repo: &Path,
    receipt: &WriteReceipt,
) -> Result<(), ApiError> {
    let report = repo_port.restore(repo, receipt).await?;
    if let Some(error) = report.into_failure_error() {
        return Err(error.into());
    }
    Ok(())
}

async fn rollback_error(
    repo_port: &Arc<dyn IntentRepoPort>,
    repo: &Path,
    receipt: &WriteReceipt,
    error: ApiError,
) -> ApiError {
    match restore_receipt(repo_port, repo, receipt).await {
        Ok(()) => error,
        Err(restore_error) => restore_error,
    }
}

async fn rollback_nod_error(
    repo_port: &Arc<dyn IntentRepoPort>,
    repo: &Path,
    receipt: &WriteReceipt,
    error: NodError,
) -> ApiError {
    rollback_error(repo_port, repo, receipt, error.into()).await
}

fn add_context(error: NodError, context: String) -> NodError {
    match error {
        NodError::ConfigLayer { code, detail } => NodError::ConfigLayer {
            code,
            detail: format!("{detail} ({context})"),
        },
        other => other,
    }
}

fn source_digest(source: &SourceState) -> String {
    if let Some(digest) = &source.snapshot.digest {
        return digest.clone();
    }
    if let Some(tree) = &source.tree {
        return format!("tree:{tree}");
    }
    format!("rev:{}", source.snapshot.revision)
}

fn loader_summary(detection: &LoaderFileDetection) -> LoaderSummary {
    match detection {
        LoaderFileDetection::Canonical { version, digest } => LoaderSummary {
            version: Some(version.clone()),
            digest: Some(digest.clone()),
        },
        LoaderFileDetection::Modified { digest } => LoaderSummary {
            version: None,
            digest: Some(digest.clone()),
        },
        LoaderFileDetection::Frozen { digest } => LoaderSummary {
            version: None,
            digest: Some(digest.clone()),
        },
        LoaderFileDetection::Missing | LoaderFileDetection::Unknown => LoaderSummary {
            version: None,
            digest: None,
        },
    }
}

async fn lock_digest(service: &ConfigLayerService, source: &SourceState) -> String {
    service
        .source_fetch
        .lock_digest(source)
        .await
        .unwrap_or_else(|_| "none".to_string())
}

fn preview_for_systems(
    surface: &Arc<dyn nod_domain::ports::config_layer::SurfaceAdapterPort>,
    set: &IntentSet,
    systems: &[String],
    service: &ConfigLayerService,
) -> PreviewSummary {
    let mut parts = Vec::new();
    for system in systems {
        let rendered = surface.render(set, system);
        if !rendered.is_empty() {
            parts.push(rendered.trim_end_matches('\n').to_string());
        }
    }
    let raw = if parts.is_empty() {
        String::new()
    } else {
        format!("{}\n", parts.join("\n"))
    };
    let (nix, redacted) = service.redaction_rules().redact_text(&raw);
    PreviewSummary { nix, redacted }
}

fn change_reports(
    applied: &nod_domain::config_intent::AppliedChanges,
    before: &IntentSet,
) -> Result<Vec<ProposeChangeReport>, NodError> {
    let mut reports = Vec::with_capacity(applied.changes.len());
    for change in &applied.changes {
        let (op, path, module, systems, digest) =
            if change.action == nod_domain::config_intent::FileAction::Deleted {
                let old = before.get(&change.id).ok_or_else(|| {
                    NodError::config_layer(
                        "config.intent_not_found",
                        format!("intent `{}` does not exist", change.id),
                    )
                })?;
                (
                    "retract".to_string(),
                    old.path.clone(),
                    old.module.clone(),
                    old.scope.systems.clone(),
                    document_digest(old)?,
                )
            } else {
                let document = change
                    .document
                    .as_ref()
                    .or_else(|| applied.set.get(&change.id))
                    .ok_or_else(|| {
                        NodError::config_layer(
                            "config.intent_invalid",
                            format!("missing document for `{}`", change.id),
                        )
                    })?;
                (
                    document.op.as_str().to_string(),
                    document.path.clone(),
                    document.module.clone(),
                    document.scope.systems.clone(),
                    document_digest(document)?,
                )
            };
        reports.push(ProposeChangeReport {
            id: change.id.clone(),
            op,
            path,
            module,
            systems,
            file: format!("{LAYOUT_V1_INTENTS_DIR}/{}", change.id.file_name()),
            file_action: change.action,
            digest,
        });
    }
    Ok(reports)
}

fn proposal_digest_input(
    pre_source: &SourceState,
    lock_digest: String,
    set: &IntentSet,
    loader: &LoaderSummary,
    in_scope: &[String],
    environment: &EvalEnvironment,
) -> ProposalDigestInput {
    let mut resolved_scope = BTreeMap::new();
    for system in in_scope {
        resolved_scope.insert(system.clone(), expected_markers(set, system));
    }
    ProposalDigestInput {
        base_digest: source_digest(pre_source),
        lock_digest,
        intent_set_digest: intent_set_digest(set),
        loader_version: loader.version.clone().unwrap_or_else(|| "none".to_string()),
        resolved_scope,
        environment_digest: environment_digest(environment),
    }
}

fn no_change_check_report(
    service: &ConfigLayerService,
    surface: &Arc<dyn nod_domain::ports::config_layer::SurfaceAdapterPort>,
    pre_source: &SourceState,
) -> CheckReport {
    let capabilities = surface.capabilities();
    let source = pre_source.summary();
    let base_equal = ProofResult::not_evaluated(reason::BASE_EQUAL);
    CheckReport {
        schema_version: 1,
        status: CheckStatus::NoChanges,
        base: source.clone(),
        candidate: source,
        base_view: BaseViewSummary {
            available: capabilities.base_view,
            used: false,
            reason: if capabilities.base_view {
                None
            } else {
                Some("base_view_unavailable".to_string())
            },
        },
        environment: EvalEnvironment::default(),
        limits: service.limits.clone(),
        coverage: build_coverage(
            surface.surface_id(),
            surface.discovered_via(),
            capabilities,
            surface.unsupported_surfaces(),
            surface.coverage_limitations(),
        ),
        proof: ProofLevels {
            schema_syntax: base_equal.clone(),
            structural: base_equal.clone(),
            value_paired: base_equal.clone(),
            isolation_target_path: base_equal.clone(),
            isolation_closure: base_equal.clone(),
            full_systems: base_equal,
        },
        systems: Vec::new(),
        drift: Vec::new(),
        brings: None,
    }
}

fn report_has_timeout(report: &CheckReport) -> bool {
    let timed_out = |result: &ProofResult| {
        matches!(
            result,
            ProofResult::Unprovable { reason } | ProofResult::NotEvaluated { reason }
                if reason.code == reason::TIMEOUT
        )
    };
    timed_out(&report.proof.schema_syntax)
        || timed_out(&report.proof.structural)
        || timed_out(&report.proof.value_paired)
        || timed_out(&report.proof.isolation_target_path)
        || timed_out(&report.proof.isolation_closure)
        || timed_out(&report.proof.full_systems)
        || report.systems.iter().any(|system| {
            timed_out(&system.proof.schema_syntax)
                || timed_out(&system.proof.structural)
                || timed_out(&system.proof.value_paired)
                || timed_out(&system.proof.isolation_target_path)
                || timed_out(&system.proof.isolation_closure)
                || timed_out(&system.proof.full_systems)
        })
}

fn timeout_error() -> NodError {
    NodError::config_layer(
        "config.evaluation_timeout",
        "proposal proof exceeded the total timeout; changes reverted",
    )
}

/// Executes `config_propose`.
pub async fn execute(
    service: &ConfigLayerService,
    request: ProposeRequest,
) -> Result<ProposeReport, ApiError> {
    // L0 static: layout, surface, basic document shape, reserved paths, secrets.
    if service.intents_dir.trim_matches('/') != LAYOUT_V1_INTENTS_DIR {
        return Err(NodError::config_layer(
            "config.layout_unsupported",
            format!(
                "writes require intents_dir = `{LAYOUT_V1_INTENTS_DIR}` (layout v1); configured `{}`",
                service.intents_dir
            ),
        )
        .into());
    }
    let surface = service.select_surface(request.surface.as_deref())?;
    let reserved_prefixes = surface.reserved_prefixes();
    let selector_prefixes = surface.selector_label_prefixes();
    if !request.refresh.is_empty() && (!request.changes.is_empty() || request.undo.is_some()) {
        return Err(NodError::config_layer(
            "config.intent_invalid",
            "refresh is exclusive with changes and undo",
        )
        .into());
    }
    let mut refresh_seen = BTreeSet::new();
    for id in &request.refresh {
        if !refresh_seen.insert(id.clone()) {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                format!("duplicate refresh id `{id}`"),
            )
            .into());
        }
    }
    let will_write_v2 = request.changes.iter().any(|change| match change {
        ProposeChange::Upsert {
            document,
            freeze_ack,
        } => required_schema_version(document) == INTENT_SCHEMA_V2 || *freeze_ack,
        ProposeChange::Remove(_) => true,
        ProposeChange::Adopt { scope, .. } => scope.selector.is_some(),
        ProposeChange::Retract(_) => false,
    });
    if will_write_v2 {
        let quick_source = service
            .source_fetch
            .working_tree_source(&request.repo)
            .await?;
        if let LoaderFileDetection::Canonical { version, .. } =
            surface.loader_file_detection(&quick_source)
        {
            if version == "1" {
                return Err(loader_upgrade_required().into());
            }
        }
    }
    for change in &request.changes {
        let ProposeChange::Upsert { document, .. } = change else {
            continue;
        };
        if document.scope.selector.is_none() || !document.scope.systems.is_empty() {
            validate_document(document)?;
        }
        if let Some(module) = &document.module {
            module.validate()?;
        }
        if let Some(path) = &document.path {
            if is_reserved_path(path, &reserved_prefixes) {
                return Err(NodError::config_layer(
                    "config.reserved_path",
                    format!(
                        "path `{}` is reserved by the surface",
                        path.display_dotted()
                    ),
                )
                .into());
            }
            if let Some(value) = &document.value {
                if service
                    .redaction_rules()
                    .value_contains_secret_in_values(value.data())
                {
                    return Err(NodError::config_layer(
                        "config.secret_value_refused",
                        format!(
                            "intent `{}` value for `{}` looks secret; intents are stored in the world-readable Nix store",
                            document.id,
                            path.display_dotted()
                        ),
                    )
                    .into());
                }
            }
        }
    }
    let repo_port = service.intent_repo().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "no intent repository adapter is bound",
        ))
    })?;
    let deadline = Instant::now() + Duration::from_secs(PROPOSE_TOTAL_TIMEOUT_SECS);

    // Lock + P (pre-write working tree snapshot).
    let _lock = repo_port
        .lock(&request.repo, Duration::from_secs(5))
        .await?;
    let pre_source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let loader_detection = surface.loader_file_detection(&pre_source);
    let loader = loader_summary(&loader_detection);
    let loader_version = match &loader_detection {
        LoaderFileDetection::Canonical { version, .. } => Some(version.clone()),
        _ => None,
    };
    match &loader_detection {
        LoaderFileDetection::Missing => {
            return Err(NodError::config_layer(
                "config.anchor_missing",
                "layout v1 requires nod/loader.nix; no anchor/loader was found",
            )
            .into());
        }
        LoaderFileDetection::Modified { .. } => {
            return Err(NodError::config_layer(
                "config.loader_unrecognized",
                "nod/loader.nix does not match an embedded canonical loader digest (loader_modified)",
            )
            .into());
        }
        LoaderFileDetection::Frozen { .. } => {
            return Err(NodError::config_layer(
                "config.layout_frozen",
                "layout is frozen (hand-owned frozen module); writes are refused",
            )
            .into());
        }
        LoaderFileDetection::Canonical { version, .. } => {
            if version == "1" && will_write_v2 {
                return Err(loader_upgrade_required().into());
            }
        }
        LoaderFileDetection::Unknown => {}
    }
    let before_set = repo_port.read_intents(&pre_source).await?;

    // P evaluation (needed for selector resolution, snapshots, admission).
    let env = bounded_query(
        surface.eval_environment(&pre_source),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    let systems = bounded_query(
        surface.discover_systems(&pre_source, &env),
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
    let anchor_report =
        anchor_coverage_for(service, &surface, &pre_source, &systems, &env, deadline).await?;
    ensure_complete(&anchor_report)?;
    let discovered: BTreeMap<String, SystemRef> = systems
        .iter()
        .cloned()
        .map(|system| (system.name.clone(), system))
        .collect();

    let (undo_of, reverts) = if request.undo.is_some() {
        if !request.changes.is_empty() {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "undo is exclusive with changes",
            )
            .into());
        }
        (Some(String::new()), Vec::new())
    } else {
        (None, Vec::new())
    };
    let mut undo_of = undo_of;
    let mut reverts = reverts;
    let raw_changes: Vec<ProposeChange> = if let Some(undo_commit) = &request.undo {
        let diff = repo_port
            .commit_intent_diff(&request.repo, undo_commit)
            .await?;
        let inverted = invert_commit(&diff.before, &diff.after, &before_set)?;
        undo_of = Some(diff.commit.clone());
        reverts = vec![diff.commit.clone()];
        inverted.into_iter().map(ProposeChange::from).collect()
    } else if !request.refresh.is_empty() {
        Vec::new()
    } else {
        request.changes.clone()
    };

    let mut selector_inventory_only = false;
    let mut selector_resolutions: Vec<SelectorResolution> = Vec::new();
    let mut touched_selector = false;
    let mut prepared_changes: Vec<IntentChange> = Vec::new();
    let mut adopted: Vec<(OptionPath, Vec<String>, Value)> = Vec::new();
    let adopt_requested = request
        .changes
        .iter()
        .any(|change| matches!(change, ProposeChange::Adopt { .. }));
    let mut adopt_equivalence_failed = false;

    if !request.refresh.is_empty() {
        for id in &request.refresh {
            let existing = before_set.get(id).ok_or_else(|| {
                NodError::config_layer(
                    "config.intent_not_found",
                    format!("intent `{id}` does not exist"),
                )
            })?;
            let has_selector = existing.scope.selector.is_some();
            let has_snapshot = existing
                .freeze
                .as_ref()
                .and_then(|freeze| freeze.removed.as_ref())
                .is_some();
            if !has_selector && !has_snapshot {
                return Err(NodError::config_layer(
                    "config.refresh_not_applicable",
                    format!("intent `{id}` has neither a selector nor a remove snapshot"),
                )
                .into());
            }
            if loader_version.as_deref() == Some("1") {
                return Err(loader_upgrade_required().into());
            }
            let mut updated = existing.clone();
            updated.reason = request.reason.clone();
            updated.actor = request.actor.clone();
            if let Some(selector) = updated.scope.selector.clone() {
                let (resolved, inventory_only) =
                    resolve_selector_systems(&selector, request.inventory.as_deref(), &systems)?;
                selector_inventory_only |= inventory_only;
                touched_selector = true;
                selector_resolutions.push(SelectorResolution {
                    id: updated.id.clone(),
                    selector,
                    systems: resolved.clone(),
                });
                updated.scope.systems = resolved;
            }
            if has_snapshot {
                let path = updated.path.clone().ok_or_else(|| {
                    NodError::config_layer("config.intent_invalid", "snapshot intent requires path")
                })?;
                let removed = updated
                    .freeze
                    .as_ref()
                    .and_then(|freeze| freeze.removed.clone())
                    .unwrap_or_default();
                let (base, collection, digest, type_name) = base_snapshot(
                    service,
                    surface.as_ref(),
                    &pre_source,
                    &updated.scope.systems,
                    &discovered,
                    &path,
                    &env,
                    deadline,
                )
                .await?;
                if matches!(collection, Collection::List | Collection::Attrs)
                    && type_name_contains_package(&type_name)
                {
                    return Err(value_kind_unsupported().into());
                }
                if !matches!(collection, Collection::List | Collection::Attrs) {
                    return Err(NodError::config_layer(
                        "config.op_mismatch",
                        "remove snapshots target list or attrsOf collections only",
                    )
                    .into());
                }
                let result = snapshot_remove(&base, &removed, collection)?;
                updated.value = Some(IntentValue::Literal(result));
                updated.freeze = Some(Freeze {
                    base_digest: digest,
                    removed: Some(removed),
                });
                updated.schema_version = INTENT_SCHEMA_V2;
            }
            updated.schema_version = required_schema_version(&updated);
            validate_document(&updated)?;
            check_prepared_document(service, &reserved_prefixes, &updated)?;
            prepared_changes.push(IntentChange::Upsert(updated));
        }
    } else {
        for change in raw_changes {
            match change {
                ProposeChange::Retract(id) => {
                    prepared_changes.push(IntentChange::Retract(id));
                }
                ProposeChange::Remove(spec) => {
                    if spec.elements.is_some() == spec.keys.is_some() {
                        return Err(NodError::config_layer(
                            "config.intent_invalid",
                            "remove requires exactly one of elements or keys",
                        )
                        .into());
                    }
                    let removed: Vec<Value> = if let Some(elements) = &spec.elements {
                        if elements.is_empty() {
                            return Err(NodError::config_layer(
                                "config.intent_invalid",
                                "remove elements must not be empty",
                            )
                            .into());
                        }
                        elements.clone()
                    } else if let Some(keys) = &spec.keys {
                        if keys.is_empty() {
                            return Err(NodError::config_layer(
                                "config.intent_invalid",
                                "remove keys must not be empty",
                            )
                            .into());
                        }
                        keys.iter().map(|key| Value::String(key.clone())).collect()
                    } else {
                        Vec::new()
                    };
                    let collection = if spec.elements.is_some() {
                        Collection::List
                    } else {
                        Collection::Attrs
                    };
                    let mut scope = spec.scope.clone();
                    let pending_resolution = if let Some(selector) = scope.selector.clone() {
                        let (resolved, inventory_only) = resolve_selector_systems(
                            &selector,
                            request.inventory.as_deref(),
                            &systems,
                        )?;
                        selector_inventory_only |= inventory_only;
                        touched_selector = true;
                        scope.systems = resolved.clone();
                        Some((selector, resolved))
                    } else {
                        None
                    };
                    let (base, base_collection, digest, type_name) = base_snapshot(
                        service,
                        surface.as_ref(),
                        &pre_source,
                        &scope.systems,
                        &discovered,
                        &spec.path,
                        &env,
                        deadline,
                    )
                    .await?;
                    if matches!(base_collection, Collection::List | Collection::Attrs)
                        && type_name_contains_package(&type_name)
                    {
                        return Err(value_kind_unsupported().into());
                    }
                    let id = spec.id.clone().unwrap_or_else(|| {
                        derive_id_v2(IntentOp::Override, Some(&spec.path), None, &scope)
                    });
                    if let Some((selector, resolved)) = pending_resolution {
                        selector_resolutions.push(SelectorResolution {
                            id: id.clone(),
                            selector,
                            systems: resolved,
                        });
                    }
                    let result = snapshot_remove(&base, &removed, collection)?;
                    let document = IntentDocument {
                        schema_version: INTENT_SCHEMA_V2,
                        id,
                        surface: surface.surface_id().to_string(),
                        scope,
                        path: Some(spec.path),
                        op: IntentOp::Override,
                        value: Some(IntentValue::Literal(result)),
                        reason: request.reason.clone(),
                        actor: request.actor.clone(),
                        order: None,
                        provenance: None,
                        module: None,
                        freeze: Some(Freeze {
                            base_digest: digest,
                            removed: Some(removed),
                        }),
                    };
                    validate_document(&document)?;
                    check_prepared_document(service, &reserved_prefixes, &document)?;
                    prepared_changes.push(IntentChange::Upsert(document));
                }
                ProposeChange::Adopt { path, scope } => {
                    if scope.selector.is_none()
                        && (scope.systems.is_empty()
                            || scope.systems.windows(2).any(|pair| pair[0] >= pair[1]))
                    {
                        return Err(NodError::config_layer(
                            "config.intent_invalid",
                            "adopt scope systems must be non-empty, sorted and unique",
                        )
                        .into());
                    }
                    let mut scope = scope;
                    if let Some(selector) = &scope.selector {
                        validate_selector(selector)?;
                    }
                    let pending_resolution = if let Some(selector) = scope.selector.clone() {
                        if loader_version.as_deref() == Some("1") {
                            return Err(loader_upgrade_required().into());
                        }
                        let (resolved, inventory_only) = resolve_selector_systems(
                            &selector,
                            request.inventory.as_deref(),
                            &systems,
                        )?;
                        selector_inventory_only |= inventory_only;
                        touched_selector = true;
                        scope.systems = resolved.clone();
                        Some((selector, resolved))
                    } else {
                        None
                    };
                    for system_name in &scope.systems {
                        if !discovered.contains_key(system_name) {
                            return Err(NodError::config_layer(
                                "config.system_not_found",
                                format!("system `{system_name}` was not discovered"),
                            )
                            .into());
                        }
                    }
                    if before_set
                        .iter()
                        .any(|(_, document)| document.path.as_ref() == Some(&path))
                    {
                        return Err(NodError::config_layer(
                            "config.adopt_not_hand_owned",
                            format!(
                                "path `{}` already has an intent; adopt requires a hand-owned value",
                                path.display_dotted()
                            ),
                        )
                        .into());
                    }
                    let id = derive_id_v2(IntentOp::Set, Some(&path), None, &scope);
                    if let Some((selector, resolved)) = pending_resolution {
                        selector_resolutions.push(SelectorResolution {
                            id: id.clone(),
                            selector,
                            systems: resolved,
                        });
                    }
                    let mut agreed_value: Option<Value> = None;
                    for system_name in &scope.systems {
                        let system = discovered
                            .get(system_name)
                            .expect("discovered system checked above");
                        let observation = match bounded_query(
                            surface.query_base_view(
                                &pre_source,
                                system,
                                &SurfaceQuery::Option {
                                    path: path.clone(),
                                    include_descriptor: true,
                                    include_definitions: true,
                                },
                                &env,
                                false,
                            ),
                            deadline,
                            service.limits.query_timeout_secs,
                        )
                        .await
                        {
                            Ok(Observation::Option {
                                mut observation, ..
                            }) => {
                                nod_domain::config_layer::sort_definitions(
                                    &mut observation.definitions,
                                );
                                observation
                            }
                            Ok(_) => {
                                return Err(NodError::config_layer(
                                    "config.invalid_result",
                                    "adapter returned a non-option observation for adopt",
                                )
                                .into())
                            }
                            Err(error) => return Err(error.into()),
                        };
                        if !observation.origin_status.available
                            || observation
                                .definitions
                                .iter()
                                .any(|definition| definition.owner == DefinitionOwner::Unknown)
                        {
                            return Err(NodError::config_layer(
                                "config.adopt_not_hand_owned",
                                format!(
                                    "definition origins are unavailable for `{}` on system `{system_name}`",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        if observation
                            .definitions
                            .iter()
                            .any(|definition| definition.owner == DefinitionOwner::Nod)
                        {
                            return Err(NodError::config_layer(
                                "config.adopt_not_hand_owned",
                                format!(
                                    "path `{}` has a nod-owned definition on system `{system_name}`",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        if !observation
                            .definitions
                            .iter()
                            .any(|definition| definition.owner == DefinitionOwner::Hand)
                        {
                            return Err(NodError::config_layer(
                                "config.adopt_not_hand_owned",
                                format!(
                                    "path `{}` has no hand-owned definition on system `{system_name}`",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        let value = match &observation.value {
                            ValueRepr::Json { value } => value.clone(),
                            ValueRepr::Redacted { .. } => {
                                return Err(NodError::config_layer(
                                    "config.secret_value_refused",
                                    format!(
                                        "value at `{}` looks secret and cannot be adopted",
                                        path.display_dotted()
                                    ),
                                )
                                .into())
                            }
                            ValueRepr::Unavailable {
                                reason: Some(code),
                            } if code == reason::OPTION_NOT_DECLARED => {
                                return Err(NodError::config_layer(
                                    "config.option_not_found",
                                    format!("option `{}` is not declared", path.display_dotted()),
                                )
                                .into())
                            }
                            _ => {
                                return Err(NodError::config_layer(
                                    "config.adopt_value_unrepresentable",
                                    format!(
                                        "effective value at `{}` is not JSON-serializable and cannot be adopted",
                                        path.display_dotted()
                                    ),
                                )
                                .into())
                            }
                        };
                        if service
                            .redaction_rules()
                            .value_contains_secret_in_values(&value)
                        {
                            return Err(NodError::config_layer(
                                "config.secret_value_refused",
                                format!(
                                    "value at `{}` looks secret and cannot be adopted",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        let admission =
                            match bounded_query(
                                surface.query_base_view(
                                    &pre_source,
                                    system,
                                    &SurfaceQuery::Admissibility {
                                        path: path.clone(),
                                        op: IntentOp::Set,
                                        value: IntentValue::literal(value.clone()),
                                    },
                                    &env,
                                    false,
                                ),
                                deadline,
                                service.limits.query_timeout_secs,
                            )
                            .await
                            {
                                Ok(Observation::Admissibility(admission)) => admission,
                                Ok(_) => return Err(NodError::config_layer(
                                    "config.invalid_result",
                                    "adapter returned a non-admissibility observation for adopt",
                                )
                                .into()),
                                Err(error) => return Err(error.into()),
                            };
                        let AdmissibilityObservation {
                            declared,
                            collection,
                            type_accepts,
                            base_priority,
                            ..
                        } = admission;
                        if !declared {
                            return Err(NodError::config_layer(
                                "config.option_not_found",
                                format!(
                                    "option `{}` is not declared on system `{system_name}`",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        if !matches!(collection, Collection::None | Collection::Record) {
                            return Err(NodError::config_layer(
                                "config.adopt_collection_unsupported",
                                format!(
                                    "adopt supports scalar or record options only; `{}` is a list or attrs collection",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        match base_priority {
                            Some(priority) if priority <= 50 => {
                                return Err(NodError::config_layer(
                                    "config.locked_by_hand",
                                    format!(
                                        "value at `{}` is locked by hand at priority {priority} on system `{system_name}`",
                                        path.display_dotted()
                                    ),
                                )
                                .into())
                            }
                            Some(100) => {}
                            Some(priority) => {
                                return Err(NodError::config_layer(
                                    "config.adopt_priority_unsupported",
                                    format!(
                                        "adopt requires highestPrio 100; `{}` has priority {priority} on system `{system_name}`",
                                        path.display_dotted()
                                    ),
                                )
                                .into())
                            }
                            None => {
                                return Err(NodError::config_layer(
                                    "config.adopt_priority_unsupported",
                                    format!(
                                        "priority metadata is unavailable for `{}` on system `{system_name}`",
                                        path.display_dotted()
                                    ),
                                )
                                .into())
                            }
                        }
                        if !type_accepts {
                            return Err(NodError::config_layer(
                                "config.value_type_mismatch",
                                format!(
                                    "effective value at `{}` does not satisfy the option type on system `{system_name}`",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                        match &agreed_value {
                            None => agreed_value = Some(value),
                            Some(first) if first == &value => {}
                            Some(_) => {
                                return Err(NodError::config_layer(
                                    "config.adopt_value_diverges",
                                    format!(
                                        "effective value at `{}` differs across in-scope systems; split the adopt per system",
                                        path.display_dotted()
                                    ),
                                )
                                .into())
                            }
                        }
                    }
                    let value = agreed_value.ok_or_else(|| {
                        NodError::config_layer(
                            "config.adopt_not_hand_owned",
                            "adopt requires at least one in-scope system",
                        )
                    })?;
                    let mut document = IntentDocument {
                        schema_version: if scope.selector.is_some() {
                            INTENT_SCHEMA_V2
                        } else {
                            nod_domain::config_intent::INTENT_SCHEMA_VERSION
                        },
                        id,
                        surface: surface.surface_id().to_string(),
                        scope: scope.clone(),
                        path: Some(path.clone()),
                        op: IntentOp::Set,
                        value: Some(IntentValue::literal(value.clone())),
                        reason: request.reason.clone(),
                        actor: request.actor.clone(),
                        order: None,
                        provenance: None,
                        module: None,
                        freeze: None,
                    };
                    document.schema_version =
                        nod_domain::config_intent::required_schema_version(&document);
                    validate_document(&document)?;
                    check_prepared_document(service, &reserved_prefixes, &document)?;
                    adopted.push((path, scope.systems.clone(), value));
                    prepared_changes.push(IntentChange::Upsert(document));
                }
                ProposeChange::Upsert {
                    mut document,
                    freeze_ack,
                } => {
                    if let Some(selector) = document.scope.selector.clone() {
                        let (resolved, inventory_only) = resolve_selector_systems(
                            &selector,
                            request.inventory.as_deref(),
                            &systems,
                        )?;
                        selector_inventory_only |= inventory_only;
                        touched_selector = true;
                        selector_resolutions.push(SelectorResolution {
                            id: document.id.clone(),
                            selector,
                            systems: resolved.clone(),
                        });
                        document.scope.systems = resolved;
                    }
                    if freeze_ack && document.freeze.is_none() {
                        let path = document.path.clone().ok_or_else(|| {
                            NodError::config_layer(
                                "config.intent_invalid",
                                "freeze acknowledgment requires a path",
                            )
                        })?;
                        let (_, collection, digest, _) = base_snapshot(
                            service,
                            surface.as_ref(),
                            &pre_source,
                            &document.scope.systems,
                            &discovered,
                            &path,
                            &env,
                            deadline,
                        )
                        .await?;
                        if matches!(collection, Collection::List | Collection::Attrs)
                            && matches!(document.value, Some(IntentValue::Package(_)))
                        {
                            return Err(value_kind_unsupported().into());
                        }
                        document.freeze = Some(Freeze {
                            base_digest: digest,
                            removed: None,
                        });
                    }
                    document.schema_version = required_schema_version(&document);
                    validate_document(&document)?;
                    check_prepared_document(service, &reserved_prefixes, &document)?;
                    prepared_changes.push(IntentChange::Upsert(document));
                }
            }
        }
    }

    let applied = apply_changes(&before_set, &prepared_changes, &reserved_prefixes)?;
    if applied
        .set
        .documents
        .values()
        .any(|document| document.scope.selector.is_some())
    {
        for document in applied.set.documents.values() {
            if let Some(path) = &document.path {
                if is_reserved_path(path, &selector_prefixes) {
                    return Err(NodError::config_layer(
                        "config.selector_circular",
                        format!(
                            "intent `{}` writes selector label path `{}` while a selector intent exists",
                            document.id,
                            path.display_dotted()
                        ),
                    )
                    .into());
                }
            }
        }
    }

    let preview_systems_from_set = || {
        let mut systems: BTreeSet<String> = BTreeSet::new();
        for document in applied.set.iter().map(|(_, document)| document) {
            for system in &document.scope.systems {
                systems.insert(system.clone());
            }
        }
        systems.into_iter().collect::<Vec<_>>()
    };

    if applied.writes.is_empty() {
        let mut in_scope: BTreeSet<String> = BTreeSet::new();
        for change in &prepared_changes {
            match change {
                IntentChange::Upsert(document) => {
                    for system in &document.scope.systems {
                        in_scope.insert(system.clone());
                    }
                }
                IntentChange::Retract(id) => {
                    if let Some(old) = before_set.get(id) {
                        for system in &old.scope.systems {
                            in_scope.insert(system.clone());
                        }
                    }
                }
            }
        }
        let in_scope_vec: Vec<String> = in_scope.into_iter().collect();
        let ld = lock_digest(service, &pre_source).await;
        let environment = EvalEnvironment::default();
        let digest_input = proposal_digest_input(
            &pre_source,
            ld,
            &applied.set,
            &loader,
            &in_scope_vec,
            &environment,
        );
        let changes = change_reports(&applied, &before_set)?;
        let preview_systems = preview_systems_from_set();
        let preview = preview_for_systems(&surface, &applied.set, &preview_systems, service);
        let mut check = no_change_check_report(service, &surface, &pre_source);
        apply_selector_coverage_note(&mut check, selector_inventory_only);
        return Ok(ProposeReport {
            schema_version: 1,
            outcome: ProposeOutcome::NoChange,
            changes,
            intent_set_digest: intent_set_digest(&applied.set),
            proposal_digest: ProposalDigest::compute(&digest_input),
            loader,
            check,
            preview,
            gate: GateDecision {
                required: Vec::new(),
                satisfied: true,
                blocking: Vec::new(),
            },
            index: IndexSummary {
                staged: false,
                restored: false,
            },
            evidence: EvidenceSummary::default(),
            undo_of: undo_of.clone(),
            fallout: Vec::new(),
            drift: Vec::new(),
            selector_resolutions: selector_resolutions.clone(),
            preference: Vec::new(),
        });
    }

    // Resolve in-scope systems and target paths from prepared changes.
    let mut in_scope: BTreeSet<String> = BTreeSet::new();
    let mut target_paths: BTreeSet<OptionPath> = BTreeSet::new();
    for change in &prepared_changes {
        match change {
            IntentChange::Upsert(document) => {
                for system in &document.scope.systems {
                    in_scope.insert(system.clone());
                }
                if let Some(old) = before_set.get(&document.id) {
                    for system in &old.scope.systems {
                        in_scope.insert(system.clone());
                    }
                    if let Some(path) = &old.path {
                        target_paths.insert(path.clone());
                    }
                }
                if let Some(path) = &document.path {
                    target_paths.insert(path.clone());
                }
            }
            IntentChange::Retract(id) => {
                let old = before_set.get(id).ok_or_else(|| {
                    NodError::config_layer(
                        "config.intent_not_found",
                        format!("intent `{id}` does not exist"),
                    )
                })?;
                for system in &old.scope.systems {
                    in_scope.insert(system.clone());
                }
                if let Some(path) = &old.path {
                    target_paths.insert(path.clone());
                }
            }
        }
    }
    let in_scope_vec: Vec<String> = in_scope.into_iter().collect();
    let target_paths: Vec<_> = target_paths.into_iter().collect();
    let touched_paths: Vec<String> = applied
        .writes
        .iter()
        .map(|write| format!("{LAYOUT_V1_INTENTS_DIR}/{}", write.id.file_name()))
        .collect();
    repo_port.preflight(&request.repo, &touched_paths).await?;
    for system in &in_scope_vec {
        if !discovered.contains_key(system) {
            return Err(ApiError::from(NodError::config_layer(
                "config.system_not_found",
                format!("system '{system}' was not discovered"),
            ))
            .with_details(json!({ "system": system })));
        }
    }

    // Pre-write admissibility (P base view), exclusions and packages.
    for change in &prepared_changes {
        let IntentChange::Upsert(document) = change else {
            continue;
        };
        if document.op == IntentOp::ExcludeModule {
            let module = document.module.as_ref().ok_or_else(|| {
                NodError::config_layer("config.intent_invalid", "exclude-module requires module")
            })?;
            if module.kind == ModuleKind::RepoPath {
                let tracked = repo_port.path_tracked(&request.repo, &module.path).await?;
                if !tracked {
                    return Err(NodError::config_layer(
                        "config.module_not_imported",
                        format!(
                            "repo_path `{}` is not a tracked file or directory",
                            module.path
                        ),
                    )
                    .into());
                }
            }
            for system_name in &document.scope.systems {
                let system = discovered.get(system_name).ok_or_else(|| {
                    NodError::config_layer(
                        "config.system_not_found",
                        format!("system '{system_name}' was not discovered"),
                    )
                })?;
                let query = SurfaceQuery::ModuleGraph {
                    modules: vec![module.clone()],
                };
                let observation = bounded_query(
                    surface.query_base_view(&pre_source, system, &query, &env, false),
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await
                .map_err(|error| module_graph_error(error, system_name, &module.path))?;
                let Observation::ModuleGraph(graph) = observation else {
                    return Err(NodError::config_layer(
                        "config.module_graph_unavailable",
                        "adapter returned a non-module-graph observation",
                    )
                    .into());
                };
                let present = graph
                    .entries
                    .iter()
                    .find(|entry| entry.module == *module)
                    .is_some_and(|entry| entry.present);
                if !present {
                    return Err(NodError::config_layer(
                        "config.module_not_imported",
                        format!(
                            "module `{}:{}` is not imported on system `{system_name}`",
                            module.kind.as_str(),
                            module.path
                        ),
                    )
                    .into());
                }
            }
            continue;
        }
        let (Some(path), Some(value)) = (&document.path, &document.value) else {
            continue;
        };
        let reserved = is_reserved_path(path, &reserved_prefixes);
        for system_name in &document.scope.systems {
            let Some(system) = discovered.get(system_name) else {
                return Err(NodError::config_layer(
                    "config.system_not_found",
                    format!("system '{system_name}' was not discovered"),
                )
                .into());
            };
            let query = SurfaceQuery::Admissibility {
                path: path.clone(),
                op: document.op,
                value: value.clone(),
            };
            match bounded_query(
                surface.query_base_view(&pre_source, system, &query, &env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await
            {
                Ok(Observation::Admissibility(observation)) => {
                    if document.op == IntentOp::Add
                        && document.order.is_some()
                        && observation.collection != Collection::List
                    {
                        return Err(NodError::config_layer(
                            "config.op_mismatch",
                            format!(
                                "order is only valid for add on lists (system `{system_name}`)"
                            ),
                        )
                        .into());
                    }
                    let is_collection =
                        matches!(observation.collection, Collection::List | Collection::Attrs);
                    if document.op == IntentOp::Override
                        && is_collection
                        && matches!(document.value, Some(IntentValue::Package(_)))
                    {
                        return Err(value_kind_unsupported().into());
                    }
                    if document.freeze.is_some() {
                        if document.op != IntentOp::Override || !is_collection {
                            return Err(NodError::config_layer(
                                "config.intent_invalid",
                                "freeze is only valid for override on a List/Attrs collection",
                            )
                            .into());
                        }
                    } else if document.op == IntentOp::Override && is_collection {
                        let grandfathered = document.schema_version == 1
                            && (before_set.get(&document.id) == Some(document)
                                || undo_of.is_some());
                        if !grandfathered {
                            return Err(NodError::config_layer(
                                "config.freeze_ack_required",
                                format!(
                                    "override on collection `{}` requires freeze acknowledgment (--freeze)",
                                    path.display_dotted()
                                ),
                            )
                            .into());
                        }
                    }
                    let base_priority = observation.base_priority;
                    nod_domain::config_intent::admit(
                        document.op,
                        value.data(),
                        &observation,
                        base_priority,
                        reserved,
                    )
                    .map_err(|error| {
                        add_context(
                            error,
                            format!("system `{system_name}`, path `{}`", path.display_dotted()),
                        )
                    })?;
                }
                Ok(_) => {
                    return Err(NodError::config_layer(
                        "config.invalid_result",
                        "adapter returned a non-admissibility observation for an admissibility query",
                    )
                    .into());
                }
                Err(error) => {
                    let skip = matches!(
                        &error,
                        NodError::ConfigLayer { code, .. }
                            if code == "config.query_unsupported"
                                || code == "config.evaluation_failed"
                    );
                    if !skip {
                        return Err(error.into());
                    }
                }
            }
        }
    }
    drop(discovered);

    // Concurrency fingerprint before write, then atomic write + stage.
    let fingerprint_before = repo_port
        .status_fingerprint(&request.repo, &touched_paths)
        .await?;
    let receipt = repo_port.write(&request.repo, &applied.writes).await?;

    // Q evaluation: fresh candidate working-tree snapshot after staging.
    let post_source = match service
        .source_fetch
        .working_tree_source(&request.repo)
        .await
    {
        Ok(source) => source,
        Err(error) => {
            return Err(rollback_nod_error(&repo_port, &request.repo, &receipt, error).await)
        }
    };
    let mut check_service = service.clone();
    check_service.limits.total_timeout_secs = PROPOSE_TOTAL_TIMEOUT_SECS;
    let check_request = CheckRequest {
        repo: request.repo.clone(),
        base: None,
        surface: request.surface.clone(),
        system: None,
        paths: target_paths,
        raw: false,
        depth: CheckDepth::Full,
        base_source: Some(pre_source.clone()),
        scope_systems: Some(in_scope_vec.clone()),
        inventory: request.inventory.clone(),
        brings: request.brings,
        compare_alternatives: request.compare_alternatives,
    };
    let mut check = match check_config::execute(&check_service, check_request).await {
        Ok(report) => report,
        Err(error) => {
            return Err(rollback_error(&repo_port, &request.repo, &receipt, error).await);
        }
    };
    let mut preference: Vec<nod_domain::config_brings::RepoAlternative> = Vec::new();
    let mut target_scopes: BTreeMap<OptionPath, BTreeSet<String>> = BTreeMap::new();
    for change in &prepared_changes {
        let IntentChange::Upsert(document) = change else {
            continue;
        };
        if document.op == IntentOp::ExcludeModule {
            continue;
        }
        let Some(path) = &document.path else {
            continue;
        };
        let scoped: BTreeSet<String> = document.scope.systems.iter().cloned().collect();
        if !scoped.is_empty() {
            target_scopes
                .entry(path.clone())
                .or_default()
                .extend(scoped);
        }
    }
    for (path, target_systems) in &target_scopes {
        let observations = prefetch_target_observations(
            service,
            surface.as_ref(),
            &pre_source,
            &systems,
            target_systems,
            path,
            &env,
            deadline,
            true,
        )
        .await;
        if let Some(finding) = preference_from_observations(
            service,
            surface.as_ref(),
            &pre_source,
            &systems,
            target_systems,
            path,
            &observations,
            &env,
            deadline,
        )
        .await
        {
            preference.push(finding);
        }
    }
    if request.compare_alternatives {
        if let Some(brings_report) = check.brings.as_ref() {
            if !preference.is_empty() {
                apply_alternative_comparisons(
                    service,
                    surface.as_ref(),
                    &pre_source,
                    &systems,
                    &mut preference,
                    &target_scopes,
                    &brings_report.systems,
                    &env,
                    deadline,
                )
                .await;
            }
        }
    }
    if let Some(brings_report) = check.brings.as_mut() {
        brings_report.preference = preference.clone();
    }
    let exclusion_ids: BTreeSet<IntentId> = prepared_changes
        .iter()
        .filter_map(|change| match change {
            IntentChange::Upsert(document)
                if document.op == IntentOp::ExcludeModule
                    && before_set.get(&document.id) != Some(document) =>
            {
                Some(document.id.clone())
            }
            _ => None,
        })
        .collect();
    let fallout = match compute_fallout(
        service,
        surface.as_ref(),
        &post_source,
        &applied.set,
        &exclusion_ids,
        &in_scope_vec,
        &env,
        deadline,
    )
    .await
    {
        Ok(fallout) => fallout,
        Err(error) => {
            return Err(rollback_error(&repo_port, &request.repo, &receipt, error).await);
        }
    };
    let mut selector_unstable = false;
    if touched_selector {
        match bounded_query(
            surface.discover_systems(&post_source, &env),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(post_systems) => {
                for document in applied.set.documents.values() {
                    let Some(selector) = &document.scope.selector else {
                        continue;
                    };
                    match resolve_selector_systems(
                        selector,
                        request.inventory.as_deref(),
                        &post_systems,
                    ) {
                        Ok((resolved, _)) if resolved == document.scope.systems => {}
                        _ => selector_unstable = true,
                    }
                }
            }
            Err(_) => selector_unstable = true,
        }
    }
    let fallout_unconfirmed =
        fallout.iter().any(|entry| !entry.is_empty()) && !request.confirm_fallout;
    if !adopted.is_empty() {
        adopt_equivalence_failed = match check_adopt_equivalence(
            service,
            surface.as_ref(),
            &pre_source,
            &post_source,
            &env,
            &check,
            &adopted,
            deadline,
        )
        .await
        {
            Ok(()) => false,
            Err(_) => true,
        };
    }
    let gate = write_gate_with_extras(
        &check,
        &in_scope_vec,
        &GateExtras {
            fallout_unconfirmed,
            selector_resolution_unstable: selector_unstable,
            adopt_not_equivalent: adopt_equivalence_failed,
        },
    );
    apply_selector_coverage_note(&mut check, selector_inventory_only);
    if Instant::now() >= deadline {
        return Err(rollback_nod_error(&repo_port, &request.repo, &receipt, timeout_error()).await);
    }
    let fingerprint_after = match repo_port
        .status_fingerprint(&request.repo, &touched_paths)
        .await
    {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            return Err(rollback_nod_error(&repo_port, &request.repo, &receipt, error).await)
        }
    };
    if fingerprint_after != fingerprint_before {
        return Err(rollback_nod_error(
            &repo_port,
            &request.repo,
            &receipt,
            NodError::config_layer(
                "config.concurrent_modification",
                "workspace changed concurrently outside the touched intent paths",
            ),
        )
        .await);
    }
    let outcome = if gate.satisfied {
        if request.dry_run {
            restore_receipt(&repo_port, &request.repo, &receipt).await?;
            ProposeOutcome::DryRun
        } else {
            ProposeOutcome::Kept
        }
    } else {
        restore_receipt(&repo_port, &request.repo, &receipt).await?;
        if report_has_timeout(&check) {
            return Err(timeout_error().into());
        }
        ProposeOutcome::Reverted
    };
    let ld = lock_digest(service, &pre_source).await;
    let digest_input = proposal_digest_input(
        &pre_source,
        ld.clone(),
        &applied.set,
        &loader,
        &in_scope_vec,
        &check.environment,
    );
    let proposal_digest = ProposalDigest::compute(&digest_input);
    let mut evidence = EvidenceSummary::default();
    if outcome == ProposeOutcome::Kept {
        let head = match repo_port.head_ref(&request.repo).await {
            Ok(head) => head,
            Err(error) => {
                return Err(rollback_nod_error(&repo_port, &request.repo, &receipt, error).await)
            }
        };
        let head_tree = repo_port
            .rev_info(&request.repo, &head.commit)
            .await
            .ok()
            .map(|info| info.tree);
        let comm = committable(&pre_source, head_tree.as_deref());
        if comm.committable {
            let store = match service.evidence_store() {
                Some(store) => store,
                None => {
                    return Err(rollback_nod_error(
                        &repo_port,
                        &request.repo,
                        &receipt,
                        NodError::config_layer(
                            "config.repository_unsupported",
                            "no evidence store adapter is bound",
                        ),
                    )
                    .await)
                }
            };
            let proven_tree = match repo_port.index_tree(&request.repo).await {
                Ok(tree) => tree,
                Err(error) => {
                    return Err(
                        rollback_nod_error(&repo_port, &request.repo, &receipt, error).await,
                    )
                }
            };
            let record = EvidenceRecord {
                schema_version: EVIDENCE_SCHEMA_VERSION,
                proposal_digest: proposal_digest.as_str().to_string(),
                operation: if undo_of.is_some() {
                    "undo".to_string()
                } else if adopt_requested {
                    "adopt".to_string()
                } else {
                    "propose".to_string()
                },
                reason: request.reason.clone(),
                head_commit: head.commit.clone(),
                proven_tree,
                touched_paths: touched_paths.clone(),
                intent_set_digest: intent_set_digest(&applied.set),
                loader_digest: loader.digest.clone().unwrap_or_else(|| "none".to_string()),
                lock_digest: ld,
                environment_digest: environment_digest(&check.environment),
                gate: gate.clone(),
                reverts: reverts.clone(),
                actor: request.actor.clone(),
                created: now(),
                patch_digest: None,
            };
            if let Err(error) = store.put(&request.repo, &record).await {
                return Err(
                    rollback_error(&repo_port, &request.repo, &receipt, error.into()).await,
                );
            }
            evidence = EvidenceSummary {
                recorded: true,
                committable: true,
                reason: None,
            };
        } else {
            evidence = EvidenceSummary {
                recorded: false,
                committable: false,
                reason: comm.reason.map(|reason| reason.code),
            };
        }
    }
    let change_reports = change_reports(&applied, &before_set)?;
    let preview = preview_for_systems(&surface, &applied.set, &in_scope_vec, service);
    let drift = check.drift.clone();
    Ok(ProposeReport {
        schema_version: 1,
        outcome,
        changes: change_reports,
        intent_set_digest: intent_set_digest(&applied.set),
        proposal_digest,
        loader,
        check,
        preview,
        gate,
        index: IndexSummary {
            staged: outcome == ProposeOutcome::Kept,
            restored: matches!(outcome, ProposeOutcome::DryRun | ProposeOutcome::Reverted),
        },
        evidence,
        undo_of,
        fallout,
        drift,
        selector_resolutions,
        preference,
    })
}

#[allow(clippy::too_many_arguments)]
async fn check_adopt_equivalence(
    service: &ConfigLayerService,
    surface: &dyn nod_domain::ports::config_layer::SurfaceAdapterPort,
    pre_source: &SourceState,
    post_source: &SourceState,
    env: &EvalEnvironment,
    check: &CheckReport,
    adopted: &[(OptionPath, Vec<String>, Value)],
    deadline: Instant,
) -> Result<(), ApiError> {
    // In-scope effective value at Q must equal P's adopted value.
    for (path, systems, expected) in adopted {
        for system_name in systems {
            let Some(system) = check
                .systems
                .iter()
                .find(|entry| entry.system.name == *system_name)
                .map(|entry| entry.system.clone())
            else {
                return Err(NodError::config_layer(
                    reason::ADOPT_NOT_EQUIVALENT,
                    format!("system `{system_name}` missing from check report"),
                )
                .into());
            };
            let observation = match bounded_query(
                surface.query(
                    post_source,
                    &system,
                    &SurfaceQuery::Option {
                        path: path.clone(),
                        include_descriptor: false,
                        include_definitions: false,
                    },
                    env,
                    false,
                ),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await
            {
                Ok(Observation::Option { observation, .. }) => observation,
                _ => {
                    return Err(NodError::config_layer(
                        reason::ADOPT_NOT_EQUIVALENT,
                        format!(
                            "cannot read value at `{}` on system `{system_name}` after adopt",
                            path.display_dotted()
                        ),
                    )
                    .into())
                }
            };
            let matches =
                matches!(&observation.value, ValueRepr::Json { value } if value == expected);
            if !matches {
                return Err(NodError::config_layer(
                    reason::ADOPT_NOT_EQUIVALENT,
                    format!(
                        "value at `{}` on system `{system_name}` changed across adopt",
                        path.display_dotted()
                    ),
                )
                .into());
            }
        }
    }
    // Every discovered system's toplevel drvPath and assertions must be
    // Equal or SourceCouplingOnly.
    let timeout = service.limits.closure_timeout_secs;
    for entry in &check.systems {
        let system = &entry.system;
        let Some(full) = &entry.full_system else {
            return Err(NodError::config_layer(
                reason::ADOPT_NOT_EQUIVALENT,
                format!("system `{}` has no full-system report", system.name),
            )
            .into());
        };
        let after_drv = full.drv_path.clone();
        let after_assertions = full.failed_assertions.clone();
        let before = query_closure(
            surface, pre_source, system, env, false, true, deadline, timeout,
        )
        .await
        .map_err(|reason_obj| {
            NodError::config_layer(
                reason::ADOPT_NOT_EQUIVALENT,
                format!(
                    "system `{}` closure at P is unavailable ({})",
                    system.name, reason_obj.code
                ),
            )
        })?;
        if before.evaluation_failed || before.drv_path.is_none() || after_drv.is_none() {
            return Err(NodError::config_layer(
                reason::ADOPT_NOT_EQUIVALENT,
                format!("system `{}` toplevel closure did not evaluate", system.name),
            )
            .into());
        }
        if before.failed_assertions != after_assertions {
            return Err(NodError::config_layer(
                reason::ADOPT_NOT_EQUIVALENT,
                format!(
                    "system `{}` failed assertions changed across adopt",
                    system.name
                ),
            )
            .into());
        }
        if before.drv_path != after_drv {
            let diff = derivation_diff_for(
                service,
                before.drv_path.as_deref(),
                after_drv.as_deref(),
                Some(pre_source),
                Some(post_source),
                deadline,
                timeout,
            )
            .await;
            if !matches!(
                diff,
                SystemDerivationDiff::Equal | SystemDerivationDiff::SourceCouplingOnly
            ) {
                return Err(NodError::config_layer(
                    reason::ADOPT_NOT_EQUIVALENT,
                    format!(
                        "system `{}` toplevel closure changed beyond source coupling ({})",
                        system.name,
                        diff.detail_redacted()
                    ),
                )
                .into());
            }
        }
    }
    Ok(())
}

fn loader_upgrade_required() -> NodError {
    NodError::config_layer(
        "config.loader_upgrade_required",
        "this change requires intent schema v2/loader v2; run `nod config init --upgrade` first",
    )
}

fn value_kind_unsupported() -> NodError {
    NodError::config_layer(
        "config.value_kind_unsupported",
        "override/remove on package lists is deferred in CFG-4b",
    )
}

fn apply_selector_coverage_note(check: &mut CheckReport, inventory_only: bool) {
    if !inventory_only {
        return;
    }
    check
        .coverage
        .limitations
        .push(reason::SELECTOR_INVENTORY_ONLY_HOSTS.to_string());
    check.coverage.limitations.sort();
    check.coverage.limitations.dedup();
}

fn check_prepared_document(
    service: &ConfigLayerService,
    reserved_prefixes: &[Vec<String>],
    document: &IntentDocument,
) -> Result<(), ApiError> {
    validate_document(document)?;
    if let Some(path) = &document.path {
        if is_reserved_path(path, reserved_prefixes) {
            return Err(NodError::config_layer(
                "config.reserved_path",
                format!(
                    "path `{}` is reserved by the surface",
                    path.display_dotted()
                ),
            )
            .into());
        }
        if let Some(value) = &document.value {
            if service
                .redaction_rules()
                .value_contains_secret_in_values(value.data())
            {
                return Err(NodError::config_layer(
                    "config.secret_value_refused",
                    format!(
                        "intent `{}` value for `{}` looks secret; intents are stored in the world-readable Nix store",
                        document.id,
                        path.display_dotted()
                    ),
                )
                .into());
            }
        }
    }
    Ok(())
}

fn resolve_selector_systems(
    selector: &Selector,
    inventory: Option<&[HostEntity]>,
    discovered: &[SystemRef],
) -> Result<(Vec<String>, bool), ApiError> {
    let Some(inventory) = inventory else {
        return Err(NodError::config_layer(
            "config.selector_inventory_unavailable",
            "fleet inventory is unavailable for selector resolution; retry with host discovery",
        )
        .into());
    };
    let discovered_names: BTreeSet<String> = discovered
        .iter()
        .map(|system| system.name.clone())
        .collect();
    let inventory_names: BTreeSet<String> =
        inventory.iter().map(|host| host.name.clone()).collect();
    if let Some(missing) = discovered_names
        .iter()
        .find(|name| !inventory_names.contains(*name))
    {
        return Err(NodError::config_layer(
            "config.selector_inventory_unavailable",
            format!(
                "fleet inventory is missing discovered system `{missing}` (degraded discovery); retry"
            ),
        )
        .into());
    }
    let selected = TargetSelection::select(
        inventory.to_vec(),
        None,
        selector.tag.as_deref(),
        selector.role.as_deref(),
        selector.all,
        "",
    );
    let inventory_only = selected
        .iter()
        .any(|host| !discovered_names.contains(&host.name) || !host.has_closure());
    let mut resolved: Vec<String> = selected
        .iter()
        .filter(|host| discovered_names.contains(&host.name))
        .map(|host| host.name.clone())
        .collect();
    resolved.sort();
    resolved.dedup();
    if resolved.is_empty() {
        return Err(NodError::config_layer(
            "config.selector_empty",
            "selector resolved to no in-scope systems",
        )
        .into());
    }
    Ok((resolved, inventory_only))
}

fn module_graph_error(error: NodError, system: &str, path: &str) -> NodError {
    match &error {
        NodError::ConfigLayer { code, .. }
            if code == "config.module_graph_unavailable"
                || code == "config.module_not_imported" =>
        {
            error
        }
        _ => NodError::config_layer(
            "config.module_graph_unavailable",
            format!("module graph is unavailable on system `{system}` for `{path}`: {error}"),
        ),
    }
}

fn collection_from_type_name(type_name: &str) -> Collection {
    if type_name.contains("listOf") {
        Collection::List
    } else if type_name.contains("attrsOf") || type_name.contains("freeform") {
        Collection::Attrs
    } else if type_name.contains("submodule") {
        Collection::Record
    } else {
        Collection::None
    }
}

fn type_name_contains_package(type_name: &str) -> bool {
    type_name.contains("package") && (type_name.contains("listOf") || type_name.contains("attrsOf"))
}

#[allow(clippy::too_many_arguments)]
async fn base_option_value(
    service: &ConfigLayerService,
    surface: &dyn nod_domain::ports::config_layer::SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    path: &OptionPath,
    env: &EvalEnvironment,
    deadline: Instant,
) -> Result<(Value, Collection, String), ApiError> {
    let query = SurfaceQuery::Option {
        path: path.clone(),
        include_descriptor: true,
        include_definitions: false,
    };
    let observation = bounded_query(
        surface.query_base_view(source, system, &query, env, false),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    let Observation::Option {
        descriptor,
        observation,
        ..
    } = observation
    else {
        return Err(NodError::config_layer(
            "config.invalid_result",
            "adapter returned a non-option observation for a base option query",
        )
        .into());
    };
    let type_name = descriptor
        .as_ref()
        .map(|descriptor| descriptor.type_name.clone())
        .unwrap_or_default();
    let collection = collection_from_type_name(&type_name);
    let value = match &observation.value {
        ValueRepr::Json { value } => value.clone(),
        ValueRepr::Unavailable { reason: Some(code) } if code == reason::OPTION_NOT_DECLARED => {
            return Err(NodError::config_layer(
                "config.option_not_found",
                format!("option `{}` is not declared", path.display_dotted()),
            )
            .into());
        }
        ValueRepr::Unserializable { reason: Some(code) } if code == "package_value" => {
            return Err(value_kind_unsupported().into());
        }
        _ => {
            return Err(NodError::config_layer(
                "config.snapshot_unrepresentable",
                format!(
                    "base value at `{}` is not JSON-serializable for a snapshot",
                    path.display_dotted()
                ),
            )
            .into());
        }
    };
    Ok((value, collection, type_name))
}

#[allow(clippy::too_many_arguments)]
async fn base_snapshot(
    service: &ConfigLayerService,
    surface: &dyn nod_domain::ports::config_layer::SurfaceAdapterPort,
    source: &SourceState,
    systems: &[String],
    discovered: &BTreeMap<String, SystemRef>,
    path: &OptionPath,
    env: &EvalEnvironment,
    deadline: Instant,
) -> Result<(Value, Collection, String, String), ApiError> {
    let mut first: Option<(Value, Collection, String, String)> = None;
    for name in systems {
        let system = discovered.get(name).ok_or_else(|| {
            NodError::config_layer(
                "config.system_not_found",
                format!("system `{name}` was not discovered"),
            )
        })?;
        let (value, collection, type_name) =
            base_option_value(service, surface, source, system, path, env, deadline).await?;
        let digest = base_digest(&value);
        match &first {
            None => first = Some((value, collection, digest, type_name)),
            Some((_, _, first_digest, _)) if *first_digest == digest => {}
            Some(_) => {
                return Err(NodError::config_layer(
                    "config.snapshot_base_diverges",
                    format!(
                        "base value digest at `{}` differs across in-scope systems; split the intent per system",
                        path.display_dotted()
                    ),
                )
                .into());
            }
        }
    }
    first.ok_or_else(|| {
        NodError::config_layer(
            "config.intent_invalid",
            "snapshot requires at least one system",
        )
        .into()
    })
}

#[allow(clippy::too_many_arguments)]
async fn compute_fallout(
    service: &ConfigLayerService,
    surface: &dyn nod_domain::ports::config_layer::SurfaceAdapterPort,
    candidate_source: &SourceState,
    intent_set: &IntentSet,
    exclusion_ids: &BTreeSet<IntentId>,
    in_scope: &[String],
    env: &EvalEnvironment,
    deadline: Instant,
) -> Result<Vec<ExclusionFallout>, ApiError> {
    let mut reports = Vec::new();
    for document in intent_set.documents.values() {
        if document.op != IntentOp::ExcludeModule || !exclusion_ids.contains(&document.id) {
            continue;
        }
        let Some(module) = &document.module else {
            continue;
        };
        let systems: Vec<String> = document
            .scope
            .systems
            .iter()
            .filter(|name| in_scope.contains(name))
            .cloned()
            .collect();
        if systems.is_empty() {
            continue;
        }
        let mut removed_modules: BTreeSet<String> = BTreeSet::new();
        let mut modules_truncated = false;
        let mut removed_options: BTreeSet<OptionPath> = BTreeSet::new();
        for system_name in &systems {
            let system = SystemRef {
                surface_id: surface.surface_id().to_string(),
                name: system_name.clone(),
                closure_attr: format!(
                    "nixosConfigurations.{system_name}.config.system.build.toplevel"
                ),
            };
            let graph_query = SurfaceQuery::ModuleGraph {
                modules: vec![module.clone()],
            };
            let graph = bounded_query(
                surface.query(candidate_source, &system, &graph_query, env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await?;
            let Observation::ModuleGraph(graph) = graph else {
                return Err(NodError::config_layer(
                    "config.module_graph_unavailable",
                    "adapter returned a non-module-graph observation",
                )
                .into());
            };
            if let Some(entry) = graph.entries.iter().find(|entry| entry.module == *module) {
                modules_truncated |= entry.files_truncated;
                for file in &entry.files {
                    removed_modules.insert(file.clone());
                }
            }
            let q_paths = bounded_query(
                surface.query(
                    candidate_source,
                    &system,
                    &SurfaceQuery::OptionPaths,
                    env,
                    false,
                ),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await?;
            let v_paths = bounded_query(
                surface.query_base_view(
                    candidate_source,
                    &system,
                    &SurfaceQuery::OptionPaths,
                    env,
                    false,
                ),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await?;
            let q_set: BTreeSet<OptionPath> = match q_paths {
                Observation::OptionPaths { paths, .. } => paths.into_iter().collect(),
                _ => {
                    return Err(NodError::config_layer(
                        "config.invalid_result",
                        "adapter returned a non-option-paths observation",
                    )
                    .into())
                }
            };
            let v_list = match v_paths {
                Observation::OptionPaths { paths, .. } => paths,
                _ => {
                    return Err(NodError::config_layer(
                        "config.invalid_result",
                        "adapter returned a non-option-paths observation",
                    )
                    .into())
                }
            };
            for path in v_list {
                if !q_set.contains(&path) {
                    removed_options.insert(path);
                }
            }
        }
        let module_count = removed_modules.len();
        if module_count > 256 {
            modules_truncated = true;
        }
        let removed_modules: Vec<String> = removed_modules.into_iter().take(256).collect();
        let removed_count = removed_options.len() as u64;
        let options_truncated = removed_options.len() > 64;
        let removed_options: Vec<OptionPath> = removed_options.into_iter().take(64).collect();
        reports.push(ExclusionFallout {
            id: document.id.clone(),
            module: module.clone(),
            removed_modules,
            removed_modules_truncated: modules_truncated,
            removed_options,
            removed_options_count: removed_count,
            removed_options_truncated: options_truncated,
        });
    }
    Ok(reports)
}
