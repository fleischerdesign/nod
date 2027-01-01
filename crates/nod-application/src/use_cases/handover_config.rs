//! `config_handover` release/detach use case (CFG-4c E5–E8).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, reason_from_error, ConfigLayerService, LAYOUT_V1_INTENTS_DIR,
    PROPOSE_TOTAL_TIMEOUT_SECS,
};
use crate::contract::ApiError;
use crate::use_cases::config_support::{
    anchor_coverage_for, derivation_diff_for, discover_with_env, ensure_complete,
    ensure_not_frozen, query_closure,
};
use nod_domain::config_drv_diff::SystemDerivationDiff;
use nod_domain::config_handover::{HandoverKind, HandoverReport, HandoverSystemReport};
use nod_domain::config_intent::{
    check_claims, environment_digest, expected_markers, intent_set_digest, is_reserved_path,
    validate_document, GateDecision, IndexSummary, IntentDocument, IntentId, ProposalDigest,
    ProposalDigestInput, ProposeOutcome, WriteReceipt,
};
use nod_domain::config_layer::{
    reason, EvalEnvironment, LoaderFileDetection, Observation, ObservationSummary,
    OptionDescriptor, OptionPath, ProofFailure, ProofReason, SourceState, SurfaceQuery, SystemRef,
    ValueRepr,
};
use nod_domain::config_patch::{parse_patch, PatchPlan};
use nod_domain::config_workspace::{
    EvidenceRecord, EvidenceSummary, NodPath, WorkspaceWrite, CFG4_REPORT_SCHEMA_VERSION,
    EVIDENCE_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::{IntentRepoPort, SurfaceAdapterPort};
use nod_domain::time::now;

/// Request for `config_handover`.
pub struct HandoverRequest {
    /// Repository root.
    pub repo: std::path::PathBuf,
    /// Release or detach.
    pub kind: HandoverKind,
    /// Named intent ids.
    pub intents: Vec<IntentId>,
    /// Exact patch bytes (required for release; optional for detach).
    pub patch: Option<Vec<u8>>,
    /// Human reason (1..500 bytes).
    pub reason: String,
    /// Prove and restore instead of keeping the staged change.
    pub dry_run: bool,
    /// Actor label for evidence.
    pub actor: String,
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

fn failure(code: &str, detail: impl Into<String>, system: Option<&str>) -> ProofFailure {
    ProofFailure {
        code: code.to_string(),
        detail: detail.into(),
        system: system.map(str::to_string),
        path: None,
    }
}

fn failure_from_error(error: &NodError, fallback: &str, system: Option<&str>) -> ProofFailure {
    let reason_obj = reason_from_error(error, fallback);
    ProofFailure {
        code: reason_obj.code.clone(),
        detail: reason_obj.detail.unwrap_or_else(|| error.to_string()),
        system: system.map(str::to_string),
        path: None,
    }
}

fn no_hand_error(kind: HandoverKind, detail: impl Into<String>) -> NodError {
    let code = match kind {
        HandoverKind::Release => "config.release_no_hand_definition",
        HandoverKind::Detach => "config.detach_no_hand_definition",
    };
    NodError::config_layer(code, detail)
}

fn eq_code(kind: HandoverKind) -> &'static str {
    match kind {
        HandoverKind::Release => reason::RELEASE_NOT_EQUIVALENT,
        HandoverKind::Detach => reason::DETACH_NOT_EQUIVALENT,
    }
}

fn ownership_code(kind: HandoverKind) -> &'static str {
    match kind {
        HandoverKind::Release => reason::RELEASE_OWNERSHIP_NOT_MOVED,
        HandoverKind::Detach => reason::DETACH_OWNERSHIP_NOT_MOVED,
    }
}

#[allow(clippy::too_many_arguments)]
async fn query_option(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    path: &OptionPath,
    env: &EvalEnvironment,
    base_view: bool,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<(Option<OptionDescriptor>, ObservationSummary), NodError> {
    let query = SurfaceQuery::Option {
        path: path.clone(),
        include_descriptor: true,
        include_definitions: true,
    };
    let future = if base_view {
        surface.query_base_view(source, system, &query, env, false)
    } else {
        surface.query(source, system, &query, env, false)
    };
    let observation = bounded_query(future, deadline, timeout_secs).await?;
    match observation {
        Observation::Option {
            descriptor,
            mut observation,
            ..
        } => {
            nod_domain::config_layer::sort_definitions(&mut observation.definitions);
            Ok((descriptor, observation))
        }
        _ => Err(NodError::config_layer(
            "config.invalid_result",
            "adapter returned a non-option observation for an option query",
        )),
    }
}

async fn restore_one(
    repo_port: &std::sync::Arc<dyn IntentRepoPort>,
    repo: &Path,
    receipt: &WriteReceipt,
) -> Result<(), ApiError> {
    let report = repo_port.restore(repo, receipt).await?;
    if let Some(error) = report.into_failure_error() {
        return Err(error.into());
    }
    Ok(())
}

async fn restore_all(
    repo_port: &std::sync::Arc<dyn IntentRepoPort>,
    repo: &Path,
    patch_receipt: Option<&WriteReceipt>,
    intent_receipt: Option<&WriteReceipt>,
) -> Result<(), ApiError> {
    let mut first_error = None;
    if let Some(receipt) = intent_receipt {
        if let Err(error) = restore_one(repo_port, repo, receipt).await {
            first_error = Some(error);
        }
    }
    if let Some(receipt) = patch_receipt {
        if let Err(error) = restore_one(repo_port, repo, receipt).await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn restore_with_error(
    repo_port: &std::sync::Arc<dyn IntentRepoPort>,
    repo: &Path,
    patch_receipt: Option<&WriteReceipt>,
    intent_receipt: Option<&WriteReceipt>,
    error: ApiError,
) -> ApiError {
    match restore_all(repo_port, repo, patch_receipt, intent_receipt).await {
        Ok(()) => error,
        Err(restore_error) => restore_error,
    }
}

fn detach_snippet(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    selected: &[IntentDocument],
    detail: &str,
) -> ApiError {
    let mut subset = nod_domain::config_intent::IntentSet::new();
    let mut systems = BTreeSet::new();
    for document in selected {
        subset.set_document(document.clone());
        systems.extend(document.scope.systems.iter().cloned());
    }
    let mut snippet = String::new();
    for system in systems {
        let rendered = surface.render(&subset, &system);
        if rendered.trim().is_empty() {
            continue;
        }
        if !snippet.is_empty() {
            snippet.push('\n');
        }
        snippet.push_str(rendered.trim_end());
        snippet.push('\n');
    }
    let (snippet, _) = service.redaction_rules().redact_text(&snippet);
    ApiError::from(NodError::config_layer(
        "config.detach_no_hand_definition",
        format!("{detail}; paste the rendered snippet into hand Nix"),
    ))
    .with_details(json!({
        "intents": selected.iter().map(|doc| doc.id.as_str().to_string()).collect::<Vec<_>>(),
        "snippet": snippet,
    }))
}

fn literal_matches(value: &ValueRepr, document: &IntentDocument) -> bool {
    match (&document.value, value) {
        (
            Some(nod_domain::config_intent::IntentValue::Literal(expected)),
            ValueRepr::Json { value },
        ) => value == expected,
        _ => false,
    }
}

async fn package_value_ok(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    path: &OptionPath,
    env: &EvalEnvironment,
    deadline: Instant,
    timeout_secs: u64,
) -> bool {
    let query = SurfaceQuery::PackageValue { path: path.clone() };
    match bounded_query(
        surface.query(source, system, &query, env, false),
        deadline,
        timeout_secs,
    )
    .await
    {
        Ok(Observation::PackageValue(observation)) => {
            observation.expected_error.is_none()
                && !observation.drv_paths.is_empty()
                && observation.drv_paths == observation.expected_drv_paths
        }
        _ => false,
    }
}

/// Executes `config_handover`.
pub async fn execute(
    service: &ConfigLayerService,
    request: HandoverRequest,
) -> Result<HandoverReport, ApiError> {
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
    if request.reason.trim().is_empty() || request.reason.len() > 500 {
        return Err(NodError::config_layer(
            "config.intent_invalid",
            "reason must be 1..500 bytes and not blank",
        )
        .into());
    }
    if request.intents.is_empty() {
        return Err(NodError::config_layer(
            "config.intent_invalid",
            "at least one intent id is required",
        )
        .into());
    }
    let mut ids = request.intents.clone();
    ids.sort();
    ids.dedup();
    if ids.len() != request.intents.len() {
        return Err(NodError::config_layer("config.intent_invalid", "duplicate intent ids").into());
    }
    let patch_plan: Option<PatchPlan> = match request.patch.as_deref() {
        Some(bytes) => Some(parse_patch(bytes, service.redaction_rules())?),
        None => None,
    };
    if request.kind == HandoverKind::Release && patch_plan.is_none() {
        return Err(NodError::config_layer(
            "config.patch_invalid",
            "release requires a verified patch",
        )
        .into());
    }
    let surface = service.select_surface(None)?;
    let repo_port = service.intent_repo().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "no intent repository adapter is bound",
        ))
    })?;
    let deadline = Instant::now() + Duration::from_secs(PROPOSE_TOTAL_TIMEOUT_SECS);
    let _lock = repo_port
        .lock(&request.repo, Duration::from_secs(5))
        .await?;
    let pre_source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    ensure_not_frozen(&surface, &pre_source)?;
    let detection_p = surface.loader_file_detection(&pre_source);
    let clean = repo_port.tracked_clean_except(&request.repo, &[]).await?;
    let head = repo_port.head_ref(&request.repo).await?;
    let head_info = repo_port.rev_info(&request.repo, &head.commit).await?;
    let tree_ok = pre_source
        .tree
        .as_deref()
        .is_none_or(|tree| tree == head_info.tree);
    if !clean || !tree_ok {
        return Err(NodError::config_layer(
            "config.commit_tree_mismatch",
            "patch path requires a clean working tree at HEAD (B8)",
        )
        .into());
    }
    let (env_p, systems_p) = discover_with_env(service, &surface, &pre_source, deadline).await?;
    let anchor_report =
        anchor_coverage_for(service, &surface, &pre_source, &systems_p, &env_p, deadline).await?;
    ensure_complete(&anchor_report)?;
    let systems_p_by_name: BTreeMap<String, SystemRef> = systems_p
        .iter()
        .cloned()
        .map(|system| (system.name.clone(), system))
        .collect();
    let before_set = repo_port.read_intents(&pre_source).await?;

    let mut selected: Vec<IntentDocument> = Vec::with_capacity(ids.len());
    let mut in_scope: BTreeSet<String> = BTreeSet::new();
    for id in &ids {
        let document = match before_set.get(id) {
            Some(document) => document.clone(),
            None if request.kind == HandoverKind::Release => {
                return Err(
                    no_hand_error(request.kind, format!("intent `{id}` does not exist")).into(),
                )
            }
            None => {
                return Err(NodError::config_layer(
                    "config.intent_not_found",
                    format!("intent `{id}` does not exist"),
                )
                .into())
            }
        };
        if document.path.is_none() || document.value.is_none() {
            return Err(no_hand_error(
                request.kind,
                format!("intent `{id}` does not write a hand-bound option"),
            )
            .into());
        }
        for system_name in &document.scope.systems {
            if !systems_p_by_name.contains_key(system_name) {
                return Err(NodError::config_layer(
                    "config.system_not_found",
                    format!("system `{system_name}` was not discovered"),
                )
                .into());
            }
            in_scope.insert(system_name.clone());
        }
        selected.push(document);
    }
    let in_scope_systems: Vec<String> = in_scope.iter().cloned().collect();

    // Preconditions at P.
    if request.kind == HandoverKind::Release {
        let mut hand_seen = false;
        for document in &selected {
            let path = document.path.as_ref().expect("checked above");
            let expected_file = format!("{LAYOUT_V1_INTENTS_DIR}/{}", document.id.file_name());
            for system_name in &document.scope.systems {
                let system = systems_p_by_name.get(system_name).expect("checked above");
                let (_, normal) = match query_option(
                    surface.as_ref(),
                    &pre_source,
                    system,
                    path,
                    &env_p,
                    false,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        return Err(no_hand_error(
                            request.kind,
                            format!(
                                "cannot evaluate intent `{}` on system `{system_name}`: {error}",
                                document.id
                            ),
                        )
                        .into())
                    }
                };
                if !normal.origin_status.available
                    || normal.definitions.iter().any(|definition| {
                        definition.owner == nod_domain::config_layer::DefinitionOwner::Unknown
                    })
                {
                    return Err(no_hand_error(
                        request.kind,
                        "definition origin metadata is unavailable at P",
                    )
                    .into());
                }
                let nod_file_present = normal.definitions.iter().any(|definition| {
                    definition.owner == nod_domain::config_layer::DefinitionOwner::Nod
                        && definition.file.as_deref() == Some(expected_file.as_str())
                });
                let package_intent = matches!(
                    document.value,
                    Some(nod_domain::config_intent::IntentValue::Package(_))
                );
                let effective = if package_intent {
                    nod_file_present
                } else {
                    nod_file_present && literal_matches(&normal.value, document)
                };
                if !effective {
                    return Err(no_hand_error(
                        request.kind,
                        format!(
                            "intent `{}` is not effective on system `{system_name}` at P",
                            document.id
                        ),
                    )
                    .into());
                }
                let (_, base_view) = match query_option(
                    surface.as_ref(),
                    &pre_source,
                    system,
                    path,
                    &env_p,
                    true,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        return Err(no_hand_error(
                            request.kind,
                            format!(
                                "cannot read hand definitions for `{}`: {error}",
                                path.display_dotted()
                            ),
                        )
                        .into())
                    }
                };
                if !base_view.origin_status.available
                    || base_view.definitions.iter().any(|definition| {
                        definition.owner == nod_domain::config_layer::DefinitionOwner::Unknown
                    })
                {
                    return Err(no_hand_error(
                        request.kind,
                        "definition origin metadata is unavailable at P",
                    )
                    .into());
                }
                if base_view.definitions.iter().any(|definition| {
                    definition.owner == nod_domain::config_layer::DefinitionOwner::Hand
                }) {
                    hand_seen = true;
                }
            }
        }
        if !hand_seen {
            return Err(no_hand_error(
                request.kind,
                "no hand-owned definition exists at P for the released path",
            )
            .into());
        }
    } else if patch_plan.is_none() {
        let mut detail: Option<String> = None;
        'check: for document in &selected {
            let path = document.path.as_ref().expect("checked above");
            for system_name in &document.scope.systems {
                let system = systems_p_by_name.get(system_name).expect("checked above");
                let (_, base_view) = match query_option(
                    surface.as_ref(),
                    &pre_source,
                    system,
                    path,
                    &env_p,
                    true,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        detail = Some(format!(
                            "cannot evaluate hand definitions on system `{system_name}`: {error}"
                        ));
                        break 'check;
                    }
                };
                if !base_view.origin_status.available
                    || base_view.definitions.iter().any(|definition| {
                        definition.owner == nod_domain::config_layer::DefinitionOwner::Unknown
                    })
                {
                    detail = Some("definition origin metadata is unavailable at P".to_string());
                    break 'check;
                }
                let has_hand = base_view.definitions.iter().any(|definition| {
                    definition.owner == nod_domain::config_layer::DefinitionOwner::Hand
                });
                let package_intent = matches!(
                    document.value,
                    Some(nod_domain::config_intent::IntentValue::Package(_))
                );
                let value_ok = if package_intent {
                    package_value_ok(
                        surface.as_ref(),
                        &pre_source,
                        system,
                        path,
                        &env_p,
                        deadline,
                        service.limits.query_timeout_secs,
                    )
                    .await
                } else {
                    literal_matches(&base_view.value, document)
                };
                if !has_hand || !value_ok {
                    detail = Some(format!(
                        "system `{system_name}` has no hand definition with the same value"
                    ));
                    break 'check;
                }
            }
        }
        if let Some(detail) = detail {
            return Err(detach_snippet(
                service,
                surface.as_ref(),
                &selected,
                &detail,
            ));
        }
    }

    if let Some(plan) = &patch_plan {
        for path in &plan.files {
            if !repo_port
                .path_tracked_regular_at_head(&request.repo, path)
                .await?
            {
                return Err(NodError::config_layer(
                    "config.patch_path_refused",
                    format!("patch path `{path}` is not a tracked regular file at HEAD"),
                )
                .into());
            }
        }
    }

    let mut touched_paths: Vec<String> = patch_plan
        .as_ref()
        .map(|plan| plan.files.clone())
        .unwrap_or_default();
    if request.kind == HandoverKind::Detach {
        for id in &ids {
            touched_paths.push(format!("{LAYOUT_V1_INTENTS_DIR}/{}", id.file_name()));
        }
    }
    touched_paths.sort();
    touched_paths.dedup();
    repo_port.preflight(&request.repo, &touched_paths).await?;
    let fingerprint_before = repo_port
        .status_fingerprint(&request.repo, &touched_paths)
        .await?;

    let patch_receipt = match (request.patch.as_deref(), &patch_plan) {
        (Some(bytes), Some(plan)) => Some(
            repo_port
                .apply_patch(&request.repo, bytes, &plan.files)
                .await?,
        ),
        _ => None,
    };
    let intent_receipt = if request.kind == HandoverKind::Detach {
        let writes: Vec<WorkspaceWrite> = ids
            .iter()
            .map(|id| WorkspaceWrite::delete(NodPath::intent(id)))
            .collect();
        match repo_port.write_paths(&request.repo, &writes).await {
            Ok(receipt) => Some(receipt),
            Err(error) => {
                return Err(restore_with_error(
                    &repo_port,
                    &request.repo,
                    patch_receipt.as_ref(),
                    None,
                    error.into(),
                )
                .await)
            }
        }
    } else {
        None
    };
    let post_source = match service
        .source_fetch
        .working_tree_source(&request.repo)
        .await
    {
        Ok(source) => source,
        Err(error) => {
            return Err(restore_with_error(
                &repo_port,
                &request.repo,
                patch_receipt.as_ref(),
                intent_receipt.as_ref(),
                error.into(),
            )
            .await)
        }
    };

    let result_set = if request.kind == HandoverKind::Detach {
        let mut set = before_set.clone();
        for id in &ids {
            set.documents.remove(id);
        }
        set
    } else {
        before_set.clone()
    };
    let (env_q, systems_q) =
        match discover_with_env(service, &surface, &post_source, deadline).await {
            Ok(value) => value,
            Err(error) => {
                return Err(restore_with_error(
                    &repo_port,
                    &request.repo,
                    patch_receipt.as_ref(),
                    intent_receipt.as_ref(),
                    error,
                )
                .await)
            }
        };
    let mut systems_q_sorted = systems_q.clone();
    systems_q_sorted.sort_by(|left, right| left.name.cmp(&right.name));
    let systems_q_by_name: BTreeMap<String, SystemRef> = systems_q_sorted
        .iter()
        .cloned()
        .map(|system| (system.name.clone(), system))
        .collect();
    let timeout = service.limits.closure_timeout_secs;
    let mut blocking: Vec<ProofFailure> = Vec::new();
    let detection_q = surface.loader_file_detection(&post_source);

    // Level 0 at Q.
    match &detection_q {
        LoaderFileDetection::Canonical { .. } => {}
        LoaderFileDetection::Modified { .. } => blocking.push(failure(
            reason::LOADER_MODIFIED,
            "nod/loader.nix does not match an embedded canonical loader digest",
            None,
        )),
        LoaderFileDetection::Missing => blocking.push(failure(
            reason::LOADER_UNRECOGNIZED,
            "nod/loader.nix is missing",
            None,
        )),
        LoaderFileDetection::Frozen { .. } => blocking.push(failure(
            "layout_frozen",
            "layout is frozen; handover requires canonical intents",
            None,
        )),
        LoaderFileDetection::Unknown => blocking.push(failure(
            reason::LOADER_UNRECOGNIZED,
            "loader file cannot be detected",
            None,
        )),
    }
    let reserved = surface.reserved_prefixes();
    for document in result_set.iter().map(|(_, document)| document) {
        if let Err(error) = validate_document(document) {
            blocking.push(failure_from_error(&error, "config.intent_invalid", None));
        }
        if let Some(path) = &document.path {
            if is_reserved_path(path, &reserved) {
                blocking.push(failure(
                    "config.reserved_path",
                    format!("intent `{}` writes a reserved path", document.id),
                    None,
                ));
            }
            if let Some(value) = &document.value {
                if service
                    .redaction_rules()
                    .value_contains_secret_in_values(value.data())
                {
                    blocking.push(failure(
                        "config.secret_value_refused",
                        format!("intent `{}` value looks secret", document.id),
                        None,
                    ));
                }
            }
        }
    }
    if let Err(error) = check_claims(&result_set, &reserved) {
        blocking.push(failure_from_error(&error, "config.duplicate_claim", None));
    }

    // Level 1 at Q.
    for system in &systems_q_sorted {
        match bounded_query(
            surface.query(
                &post_source,
                system,
                &SurfaceQuery::LoaderInfo,
                &env_q,
                false,
            ),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::LoaderInfo(loader)) => {
                if !loader.present {
                    blocking.push(failure(
                        "no_anchor",
                        "anchor loader is missing",
                        Some(&system.name),
                    ));
                } else {
                    if !loader.digest_matches {
                        blocking.push(failure(
                            if loader.digest.is_some() {
                                reason::LOADER_MODIFIED
                            } else {
                                reason::LOADER_UNRECOGNIZED
                            },
                            "loader digest mismatch or loader file missing",
                            Some(&system.name),
                        ));
                    }
                    let detected_version = match &detection_q {
                        LoaderFileDetection::Canonical { version, .. } => Some(version.as_str()),
                        _ => None,
                    };
                    if !matches!(loader.version.as_deref(), Some("1") | Some("2"))
                        || detected_version
                            .is_some_and(|version| loader.version.as_deref() != Some(version))
                    {
                        blocking.push(failure(
                            reason::LOADER_UNRECOGNIZED,
                            "loader version is unsupported or does not match the file",
                            Some(&system.name),
                        ));
                    }
                    if loader.system.as_deref() != Some(system.name.as_str()) {
                        blocking.push(failure(
                            reason::ANCHOR_SYSTEM_MISMATCH,
                            "anchor loader system does not match the discovered system",
                            Some(&system.name),
                        ));
                    }
                    let mut actual = loader.applied.clone();
                    actual.sort();
                    let expected = expected_markers(&result_set, &system.name);
                    if actual != expected {
                        blocking.push(failure(
                            reason::MARKER_MISMATCH,
                            format!("marker ids {actual:?} do not match expected {expected:?}"),
                            Some(&system.name),
                        ));
                    }
                }
            }
            Ok(_) => blocking.push(failure(
                reason::MARKER_INVALID,
                "adapter returned a non-loader observation",
                Some(&system.name),
            )),
            Err(error) => blocking.push(failure_from_error(
                &error,
                reason::CANDIDATE_EVALUATION_FAILED,
                Some(&system.name),
            )),
        }
        match bounded_query(
            surface.query_base_view(&post_source, system, &SurfaceQuery::Marker, &env_q, false),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::Marker(marker)) if marker.present && marker.ids.is_empty() => {}
            Ok(_) => blocking.push(failure(
                reason::MARKER_MISMATCH,
                "base-view anchor marker must be present with empty ids",
                Some(&system.name),
            )),
            Err(error) => blocking.push(failure_from_error(
                &error,
                reason::MARKER_MISMATCH,
                Some(&system.name),
            )),
        }
    }

    // Equivalence on every discovered system at Q.
    let equality_code = eq_code(request.kind);
    let mut system_reports: Vec<HandoverSystemReport> = Vec::new();
    for system in &systems_q_sorted {
        let before = query_closure(
            surface.as_ref(),
            &pre_source,
            system,
            &env_q,
            false,
            true,
            deadline,
            timeout,
        )
        .await;
        let after = query_closure(
            surface.as_ref(),
            &post_source,
            system,
            &env_q,
            false,
            true,
            deadline,
            timeout,
        )
        .await;
        let (before_drv, before_failed, before_ok) = match &before {
            Ok(observation) => (
                observation.drv_path.clone(),
                observation.failed_assertions.clone(),
                !observation.evaluation_failed && observation.drv_path.is_some(),
            ),
            Err(_) => (None, Vec::new(), false),
        };
        let (after_drv, after_failed, after_ok) = match &after {
            Ok(observation) => (
                observation.drv_path.clone(),
                observation.failed_assertions.clone(),
                !observation.evaluation_failed && observation.drv_path.is_some(),
            ),
            Err(_) => (None, Vec::new(), false),
        };
        let diff = if !before_ok || !after_ok {
            blocking.push(failure(
                equality_code,
                format!(
                    "system `{}`: toplevel closure did not evaluate at P or Q",
                    system.name
                ),
                Some(&system.name),
            ));
            SystemDerivationDiff::Unprovable {
                reason: ProofReason::new(reason::CLOSURE_EVALUATION_FAILED),
            }
        } else if before_failed != after_failed {
            blocking.push(failure(
                equality_code,
                format!(
                    "system `{}`: failed assertions differ across handover",
                    system.name
                ),
                Some(&system.name),
            ));
            SystemDerivationDiff::Equal
        } else if before_drv == after_drv {
            SystemDerivationDiff::Equal
        } else {
            let diff = derivation_diff_for(
                service,
                before_drv.as_deref(),
                after_drv.as_deref(),
                Some(&pre_source),
                Some(&post_source),
                deadline,
                timeout,
            )
            .await;
            match &diff {
                SystemDerivationDiff::Equal | SystemDerivationDiff::SourceCouplingOnly => {}
                SystemDerivationDiff::Changed { .. } => {
                    let code = if request.kind == HandoverKind::Release
                        && !in_scope.contains(&system.name)
                    {
                        reason::RELEASE_AFFECTS_UNCLAIMED_SYSTEMS
                    } else {
                        equality_code
                    };
                    blocking.push(failure(
                        code,
                        format!(
                            "system `{}`: closure changed with content root causes ({})",
                            system.name,
                            diff.detail_redacted()
                        ),
                        Some(&system.name),
                    ));
                }
                SystemDerivationDiff::Unprovable { reason: reason_obj } => {
                    blocking.push(failure(
                        equality_code,
                        format!(
                            "system `{}`: derivation diff is unprovable ({})",
                            system.name, reason_obj.code
                        ),
                        Some(&system.name),
                    ));
                    blocking.push(failure(
                        &reason_obj.code,
                        format!("system `{}`: derivation diff is unprovable", system.name),
                        Some(&system.name),
                    ));
                }
            }
            diff
        };
        system_reports.push(HandoverSystemReport {
            system: system.name.clone(),
            before_drv_path: before_drv,
            after_drv_path: after_drv,
            before_failed_assertions: before_failed,
            after_failed_assertions: after_failed,
            derivation_diff: diff,
        });
    }

    // Ownership moved on in-scope systems at Q.
    let moved_code = ownership_code(request.kind);
    for document in &selected {
        let path = document.path.as_ref().expect("checked above");
        let expected_file = format!("{LAYOUT_V1_INTENTS_DIR}/{}", document.id.file_name());
        for system_name in &document.scope.systems {
            let Some(system) = systems_q_by_name.get(system_name) else {
                blocking.push(failure(
                    moved_code,
                    format!("system `{system_name}` was not discovered at Q"),
                    Some(system_name),
                ));
                continue;
            };
            let (_, observation) = match query_option(
                surface.as_ref(),
                &post_source,
                system,
                path,
                &env_q,
                false,
                deadline,
                service.limits.query_timeout_secs,
            )
            .await
            {
                Ok(value) => value,
                Err(error) => {
                    blocking.push(failure_from_error(&error, moved_code, Some(system_name)));
                    continue;
                }
            };
            if !observation.origin_status.available
                || observation.definitions.iter().any(|definition| {
                    definition.owner == nod_domain::config_layer::DefinitionOwner::Unknown
                })
            {
                blocking.push(failure(
                    reason::ORIGIN_UNAVAILABLE,
                    "definition origin metadata is unavailable at Q",
                    Some(system_name),
                ));
                continue;
            }
            let package_intent = matches!(
                document.value,
                Some(nod_domain::config_intent::IntentValue::Package(_))
            );
            let value_ok = if package_intent {
                package_value_ok(
                    surface.as_ref(),
                    &post_source,
                    system,
                    path,
                    &env_q,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await
            } else {
                literal_matches(&observation.value, document)
            };
            match request.kind {
                HandoverKind::Release => {
                    let low_definitions: Vec<_> = observation
                        .definitions
                        .iter()
                        .filter(|definition| definition.priority.unwrap_or(100) <= 100)
                        .collect();
                    let only_intent = !low_definitions.is_empty()
                        && low_definitions.iter().all(|definition| {
                            definition.owner == nod_domain::config_layer::DefinitionOwner::Nod
                                && definition.file.as_deref() == Some(expected_file.as_str())
                        });
                    if !only_intent || !value_ok {
                        blocking.push(failure(
                            moved_code,
                            format!(
                                "system `{system_name}`: Q definitions at priority <=100 of `{}` must come only from intent `{}` and the effective value must equal the intent value",
                                path.display_dotted(),
                                document.id
                            ),
                            Some(system_name),
                        ));
                    }
                }
                HandoverKind::Detach => {
                    let all_hand = !observation.definitions.is_empty()
                        && observation.definitions.iter().all(|definition| {
                            definition.owner == nod_domain::config_layer::DefinitionOwner::Hand
                        });
                    if !all_hand || !value_ok {
                        blocking.push(failure(
                            moved_code,
                            format!(
                                "system `{system_name}`: Q path `{}` must have hand definitions only and the effective value must equal the detached intent value",
                                path.display_dotted()
                            ),
                            Some(system_name),
                        ));
                    }
                }
            }
        }
    }

    let gate = GateDecision {
        required: vec![
            "schema_syntax".to_string(),
            "structural".to_string(),
            "equivalence".to_string(),
            "ownership".to_string(),
        ],
        satisfied: blocking.is_empty(),
        blocking,
    };
    let fingerprint_after = match repo_port
        .status_fingerprint(&request.repo, &touched_paths)
        .await
    {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            return Err(restore_with_error(
                &repo_port,
                &request.repo,
                patch_receipt.as_ref(),
                intent_receipt.as_ref(),
                error.into(),
            )
            .await)
        }
    };
    if fingerprint_after != fingerprint_before {
        return Err(restore_with_error(
            &repo_port,
            &request.repo,
            patch_receipt.as_ref(),
            intent_receipt.as_ref(),
            NodError::config_layer(
                "config.concurrent_modification",
                "workspace changed concurrently outside the touched paths",
            )
            .into(),
        )
        .await);
    }
    let outcome = if gate.satisfied {
        if request.dry_run {
            restore_all(
                &repo_port,
                &request.repo,
                patch_receipt.as_ref(),
                intent_receipt.as_ref(),
            )
            .await?;
            ProposeOutcome::DryRun
        } else {
            ProposeOutcome::Kept
        }
    } else {
        restore_all(
            &repo_port,
            &request.repo,
            patch_receipt.as_ref(),
            intent_receipt.as_ref(),
        )
        .await?;
        ProposeOutcome::Reverted
    };

    let lock_digest = service
        .source_fetch
        .lock_digest(&pre_source)
        .await
        .unwrap_or_else(|_| "none".to_string());
    let (loader_version, loader_digest) = match &detection_p {
        LoaderFileDetection::Canonical { version, digest } => {
            (Some(version.clone()), Some(digest.clone()))
        }
        LoaderFileDetection::Modified { digest } | LoaderFileDetection::Frozen { digest } => {
            (None, Some(digest.clone()))
        }
        LoaderFileDetection::Missing | LoaderFileDetection::Unknown => (None, None),
    };
    let mut resolved_scope = BTreeMap::new();
    for system in &in_scope_systems {
        resolved_scope.insert(system.clone(), expected_markers(&result_set, system));
    }
    let environment_digest_value = environment_digest(&env_q);
    let intent_set_digest_value = intent_set_digest(&result_set);
    let digest_input = ProposalDigestInput {
        base_digest: source_digest(&pre_source),
        lock_digest: lock_digest.clone(),
        intent_set_digest: intent_set_digest_value.clone(),
        loader_version: loader_version.clone().unwrap_or_else(|| "none".to_string()),
        resolved_scope,
        environment_digest: environment_digest_value.clone(),
    };
    let proposal_digest = ProposalDigest::compute(&digest_input);
    let mut evidence = EvidenceSummary::default();
    if outcome == ProposeOutcome::Kept {
        let store = match service.evidence_store() {
            Some(store) => store,
            None => {
                return Err(restore_with_error(
                    &repo_port,
                    &request.repo,
                    patch_receipt.as_ref(),
                    intent_receipt.as_ref(),
                    NodError::config_layer(
                        "config.repository_unsupported",
                        "no evidence store adapter is bound",
                    )
                    .into(),
                )
                .await)
            }
        };
        let proven_tree = match repo_port.index_tree(&request.repo).await {
            Ok(tree) => tree,
            Err(error) => {
                return Err(restore_with_error(
                    &repo_port,
                    &request.repo,
                    patch_receipt.as_ref(),
                    intent_receipt.as_ref(),
                    error.into(),
                )
                .await)
            }
        };
        let record = EvidenceRecord {
            schema_version: EVIDENCE_SCHEMA_VERSION,
            proposal_digest: proposal_digest.as_str().to_string(),
            operation: request.kind.as_str().to_string(),
            reason: request.reason.clone(),
            head_commit: head.commit.clone(),
            proven_tree,
            touched_paths: touched_paths.clone(),
            intent_set_digest: intent_set_digest_value.clone(),
            loader_digest: loader_digest.clone().unwrap_or_else(|| "none".to_string()),
            lock_digest,
            environment_digest: environment_digest_value,
            gate: gate.clone(),
            reverts: Vec::new(),
            actor: request.actor.clone(),
            created: now(),
            patch_digest: patch_plan.as_ref().map(|plan| plan.patch_digest.clone()),
        };
        if let Err(error) = store.put(&request.repo, &record).await {
            return Err(restore_with_error(
                &repo_port,
                &request.repo,
                patch_receipt.as_ref(),
                intent_receipt.as_ref(),
                error.into(),
            )
            .await);
        }
        evidence = EvidenceSummary {
            recorded: true,
            committable: true,
            reason: None,
        };
    }
    let patch_digest = patch_plan.as_ref().map(|plan| plan.patch_digest.clone());
    Ok(HandoverReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        kind: request.kind,
        outcome,
        reason: request.reason,
        intents: ids.iter().map(|id| id.as_str().to_string()).collect(),
        patch_digest,
        proposal_digest: Some(proposal_digest.as_str().to_string()),
        intent_set_digest: intent_set_digest_value,
        systems: system_reports,
        gate,
        touched_paths,
        index: IndexSummary {
            staged: outcome == ProposeOutcome::Kept,
            restored: matches!(outcome, ProposeOutcome::DryRun | ProposeOutcome::Reverted),
        },
        evidence,
    })
}
