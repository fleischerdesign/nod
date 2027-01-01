//! `config_gate` use case: four-evaluation I3 attribution and deterministic
//! gate record bound to committed base/revision snapshots (CFG-4c E11–E13).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, reason_from_error, ConfigLayerService, PROPOSE_TOTAL_TIMEOUT_SECS,
};
use crate::contract::ApiError;
use crate::use_cases::check_config::compute_full_drift;
use crate::use_cases::config_support::{derivation_diff_for, query_closure};
use nod_domain::config_drv_diff::SystemDerivationDiff;
use nod_domain::config_gate::{
    GateAccepts, GateRecord, GateReport, GateSystemRecord, GateSystemReport, GATE_SCHEMA_VERSION,
};
use nod_domain::config_intent::{
    check_claims, environment_digest, expected_markers, intent_set_digest, is_reserved_path,
    validate_document, ClosureAttribution, GateDecision, IntentId, IntentOp,
};
use nod_domain::config_layer::{
    reason, DerivedState, EvalEnvironment, LoaderFileDetection, Observation, ObservationSummary,
    OptionDescriptor, OptionPath, ProofFailure, ProofReason, SourceState, SurfaceQuery, SystemRef,
};
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_domain::time::now;

/// Request for `config_gate`.
pub struct GateRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Base revision (ancestor).
    pub base: String,
    /// Revision; defaults to `HEAD`.
    pub revision: Option<String>,
    /// Systems whose cross-system references are accepted.
    pub accept_cross_system: Vec<String>,
    /// Whether drift findings are accepted.
    pub accept_drift: bool,
    /// Actor recorded in the gate record.
    pub actor: String,
    /// Optional fleet inventory for selector drift evaluation.
    pub inventory: Option<Vec<HostEntity>>,
}

fn gate_invalid(detail: impl Into<String>) -> NodError {
    NodError::config_layer("config.gate_base_invalid", detail)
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

async fn gate_closure_drv(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    env: &EvalEnvironment,
    base_view: bool,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<Option<String>, ProofReason> {
    match query_closure(
        surface,
        source,
        system,
        env,
        base_view,
        false,
        deadline,
        timeout_secs,
    )
    .await
    {
        Ok(observation) => {
            if observation.evaluation_failed || observation.drv_path.is_none() {
                Err(ProofReason::new(reason::CLOSURE_EVALUATION_FAILED))
            } else {
                Ok(observation.drv_path.filter(|path| !path.is_empty()))
            }
        }
        Err(reason_obj) => Err(reason_obj),
    }
}

fn root_causes_covered(
    base_to_revision: &SystemDerivationDiff,
    control_to_control: &SystemDerivationDiff,
) -> bool {
    match base_to_revision {
        SystemDerivationDiff::Equal | SystemDerivationDiff::SourceCouplingOnly => true,
        SystemDerivationDiff::Unprovable { .. } => false,
        SystemDerivationDiff::Changed { root_causes, .. } => {
            let control_roots = match control_to_control {
                SystemDerivationDiff::Changed { root_causes, .. } => root_causes.as_slice(),
                SystemDerivationDiff::SourceCouplingOnly => return true,
                SystemDerivationDiff::Equal | SystemDerivationDiff::Unprovable { .. } => &[],
            };
            root_causes.iter().all(|cause| {
                if cause.kind != nod_domain::config_drv_diff::RootCauseKind::Content {
                    return true;
                }
                control_roots.iter().any(|control| {
                    control.kind == nod_domain::config_drv_diff::RootCauseKind::Content
                        && control.derivation == cause.derivation
                        && (control.fields == cause.fields
                            || cause
                                .fields
                                .iter()
                                .all(|field| control.fields.contains(field)))
                })
            })
        }
    }
}

/// Executes `config_gate`.
pub async fn execute(
    service: &ConfigLayerService,
    request: GateRequest,
) -> Result<GateReport, ApiError> {
    let deadline = Instant::now() + Duration::from_secs(PROPOSE_TOTAL_TIMEOUT_SECS);
    let surface = service.select_surface(None)?;
    let repo = &request.repo;
    let base_input = request.base.trim();
    let revision_input = request
        .revision
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("HEAD");
    if base_input.is_empty() || base_input.starts_with('-') {
        return Err(gate_invalid("base revision must be non-empty and not start with `-`").into());
    }
    if revision_input.is_empty() || revision_input.starts_with('-') {
        return Err(gate_invalid("revision must be non-empty and not start with `-`").into());
    }
    let base_commit = service
        .source_fetch
        .resolve_revision(repo, base_input)
        .await
        .map_err(|error| {
            gate_invalid(format!(
                "cannot resolve base revision `{base_input}`: {error}"
            ))
        })?;
    let revision_commit = service
        .source_fetch
        .resolve_revision(repo, revision_input)
        .await
        .map_err(|error| {
            gate_invalid(format!(
                "cannot resolve revision `{revision_input}`: {error}"
            ))
        })?;
    let ancestor = service
        .source_fetch
        .is_ancestor(repo, &base_commit, &revision_commit)
        .await
        .map_err(|error| {
            gate_invalid(format!(
                "cannot check ancestry of `{base_commit}` and `{revision_commit}`: {error}"
            ))
        })?;
    if !ancestor {
        return Err(NodError::config_layer(
            "config.gate_base_not_ancestor",
            format!("base `{base_commit}` is not an ancestor of revision `{revision_commit}`"),
        )
        .into());
    }
    let base_source = service
        .source_fetch
        .source_at_revision(repo, &base_commit)
        .await
        .map_err(|error| {
            gate_invalid(format!(
                "cannot materialize base snapshot `{base_commit}`: {error}"
            ))
        })?;
    let revision_source = service
        .source_fetch
        .source_at_revision(repo, &revision_commit)
        .await
        .map_err(|error| {
            gate_invalid(format!(
                "cannot materialize revision snapshot `{revision_commit}`: {error}"
            ))
        })?;
    let base_set = service.read_intent_set(&base_source).await?;
    let revision_set = service.read_intent_set(&revision_source).await?;

    let mut changed_ids: Vec<String> = Vec::new();
    let mut changed_id_set: BTreeSet<IntentId> = BTreeSet::new();
    let mut in_scope: BTreeSet<String> = BTreeSet::new();
    let mut changed_paths: BTreeSet<OptionPath> = BTreeSet::new();
    let mut all_ids: BTreeSet<IntentId> = BTreeSet::new();
    for id in base_set
        .documents
        .keys()
        .chain(revision_set.documents.keys())
    {
        all_ids.insert(id.clone());
    }
    for id in all_ids {
        let before = base_set.get(&id);
        let after = revision_set.get(&id);
        if before == after {
            continue;
        }
        changed_ids.push(id.as_str().to_string());
        changed_id_set.insert(id.clone());
        for document in before.into_iter().chain(after) {
            in_scope.extend(document.scope.systems.iter().cloned());
            if let Some(path) = &document.path {
                changed_paths.insert(path.clone());
            }
        }
    }
    changed_ids.sort();
    let in_scope_systems: Vec<String> = in_scope.iter().cloned().collect();
    let changed_paths: Vec<OptionPath> = changed_paths.into_iter().collect();
    let accepts = GateAccepts {
        accept_cross_system: {
            let mut values = request.accept_cross_system.clone();
            values.sort();
            values.dedup();
            values
        },
        accept_drift: request.accept_drift,
    };
    let accept_cross: BTreeSet<String> = accepts.accept_cross_system.iter().cloned().collect();

    let env = bounded_query(
        surface.eval_environment(&revision_source),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    let systems = bounded_query(
        surface.discover_systems(&revision_source, &env),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    if systems.is_empty() {
        return Err(NodError::config_layer(
            "config.no_systems",
            "no systems were discovered at the revision",
        )
        .into());
    }
    let mut systems_sorted = systems.clone();
    systems_sorted.sort_by(|left, right| left.name.cmp(&right.name));
    let systems_by_name: BTreeMap<String, SystemRef> = systems_sorted
        .iter()
        .cloned()
        .map(|system| (system.name.clone(), system))
        .collect();
    let detection = surface.loader_file_detection(&revision_source);
    let (loader_version, loader_digest) = match &detection {
        LoaderFileDetection::Canonical { version, digest } => {
            (Some(version.clone()), Some(digest.clone()))
        }
        LoaderFileDetection::Modified { digest } => (None, Some(digest.clone())),
        LoaderFileDetection::Frozen { digest } => (None, Some(digest.clone())),
        LoaderFileDetection::Missing | LoaderFileDetection::Unknown => (None, None),
    };

    let mut blocking: Vec<ProofFailure> = Vec::new();
    // Level 0: schema/syntax, claims, reserved paths, secrets, loader file.
    match &detection {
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
            "layout is frozen; config gate requires canonical intents",
            None,
        )),
        LoaderFileDetection::Unknown => blocking.push(failure(
            reason::LOADER_UNRECOGNIZED,
            "loader file cannot be detected",
            None,
        )),
    }
    let reserved = surface.reserved_prefixes();
    for document in revision_set.iter().map(|(_, document)| document) {
        if let Err(error) = validate_document(document) {
            let failure = failure_from_error(&error, "config.intent_invalid", None);
            blocking.push(failure);
        }
        if let Some(path) = &document.path {
            if is_reserved_path(path, &reserved) {
                blocking.push(failure(
                    "config.reserved_path",
                    format!(
                        "intent `{}` writes reserved path `{}`",
                        document.id,
                        path.display_dotted()
                    ),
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
                        format!(
                            "intent `{}` value for `{}` looks secret",
                            document.id,
                            path.display_dotted()
                        ),
                        None,
                    ));
                }
            }
        }
    }
    if let Err(error) = check_claims(&revision_set, &reserved) {
        blocking.push(failure_from_error(&error, "config.duplicate_claim", None));
    }

    // Level 1: loader/anchor/marker on every discovered system.
    for system in &systems_sorted {
        let loader = match bounded_query(
            surface.query(
                &revision_source,
                system,
                &SurfaceQuery::LoaderInfo,
                &env,
                false,
            ),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::LoaderInfo(loader)) => loader,
            Ok(_) => {
                blocking.push(failure(
                    reason::MARKER_INVALID,
                    "adapter returned a non-loader observation",
                    Some(&system.name),
                ));
                continue;
            }
            Err(error) => {
                blocking.push(failure_from_error(
                    &error,
                    reason::CANDIDATE_EVALUATION_FAILED,
                    Some(&system.name),
                ));
                continue;
            }
        };
        if !loader.present {
            blocking.push(failure(
                "no_anchor",
                "anchor loader is missing on the system",
                Some(&system.name),
            ));
            continue;
        }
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
        let version_supported = matches!(loader.version.as_deref(), Some("1") | Some("2"));
        let detected_version = match &detection {
            LoaderFileDetection::Canonical { version, .. } => Some(version.as_str()),
            _ => None,
        };
        if !version_supported
            || detected_version.is_some_and(|version| loader.version.as_deref() != Some(version))
        {
            blocking.push(failure(
                reason::LOADER_UNRECOGNIZED,
                format!(
                    "unsupported loader version {:?} (detected {:?})",
                    loader.version, detected_version
                ),
                Some(&system.name),
            ));
        }
        if loader.system.as_deref() != Some(system.name.as_str()) {
            blocking.push(failure(
                reason::ANCHOR_SYSTEM_MISMATCH,
                format!(
                    "anchor loader system {:?} does not match `{}`",
                    loader.system, system.name
                ),
                Some(&system.name),
            ));
        }
        let mut actual = loader.applied.clone();
        actual.sort();
        let expected = expected_markers(&revision_set, &system.name);
        if actual != expected {
            blocking.push(failure(
                reason::MARKER_MISMATCH,
                format!("marker ids {actual:?} do not match expected {expected:?}"),
                Some(&system.name),
            ));
        }
        match bounded_query(
            surface.query_base_view(&revision_source, system, &SurfaceQuery::Marker, &env, false),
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

    // Level 2: changed paths over S (and changed exclusions).
    if !changed_paths.is_empty() {
        for system_name in &in_scope_systems {
            let Some(system) = systems_by_name.get(system_name) else {
                blocking.push(failure(
                    "config.system_not_found",
                    format!("system `{system_name}` was not discovered at the revision"),
                    Some(system_name),
                ));
                continue;
            };
            for path in &changed_paths {
                let revision_query = query_option(
                    surface.as_ref(),
                    &revision_source,
                    system,
                    path,
                    &env,
                    false,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await;
                let base_query = query_option(
                    surface.as_ref(),
                    &base_source,
                    system,
                    path,
                    &env,
                    false,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await;
                let base_view_query = query_option(
                    surface.as_ref(),
                    &revision_source,
                    system,
                    path,
                    &env,
                    true,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await;
                let (candidate_descriptor, candidate_obs) = match revision_query {
                    Ok(value) => value,
                    Err(error) => {
                        blocking.push(failure_from_error(
                            &error,
                            reason::CANDIDATE_EVALUATION_FAILED,
                            Some(system_name),
                        ));
                        continue;
                    }
                };
                let base_obs = match base_query {
                    Ok((_, observation)) => observation,
                    Err(error) => {
                        blocking.push(failure_from_error(
                            &error,
                            reason::BASE_EVALUATION_FAILED,
                            Some(system_name),
                        ));
                        continue;
                    }
                };
                let base_view_obs = match base_view_query {
                    Ok((_, observation)) => Some(observation),
                    Err(error) => {
                        blocking.push(failure_from_error(
                            &error,
                            reason::CANDIDATE_EVALUATION_FAILED,
                            Some(system_name),
                        ));
                        continue;
                    }
                };
                let state =
                    nod_domain::config_layer::derive_state(&nod_domain::config_layer::StateInput {
                        candidate: &candidate_obs,
                        base: Some(&base_obs),
                        candidate_base_view: base_view_obs.as_ref(),
                        descriptor: candidate_descriptor.as_ref(),
                        paired: true,
                        base_view_available: true,
                        value_path: false,
                        base_evaluation_failed: false,
                        candidate_evaluation_failed: false,
                    });
                match state {
                    DerivedState::Conflicting { files } => blocking.push(ProofFailure {
                        code: reason::CONFLICTING_DEFINITIONS.to_string(),
                        detail: format!(
                            "conflicting definitions at the same winning priority: {}",
                            files.join(", ")
                        ),
                        system: Some(system_name.clone()),
                        path: Some(nod_domain::config_layer::ConfigPath::option(path.clone())),
                    }),
                    DerivedState::Invalid { type_name } => blocking.push(ProofFailure {
                        code: reason::INVALID_TYPE.to_string(),
                        detail: format!("type mismatch for {type_name}"),
                        system: Some(system_name.clone()),
                        path: Some(nod_domain::config_layer::ConfigPath::option(path.clone())),
                    }),
                    DerivedState::Shadowed { files, priority } => blocking.push(ProofFailure {
                        code: "shadowed".to_string(),
                        detail: format!(
                            "intent definition shadowed by hand definition (priority {:?}): {}",
                            priority,
                            files.join(", ")
                        ),
                        system: Some(system_name.clone()),
                        path: Some(nod_domain::config_layer::ConfigPath::option(path.clone())),
                    }),
                    DerivedState::Unprovable { reason: reason_obj } => {
                        blocking.push(ProofFailure {
                            code: reason_obj.code.clone(),
                            detail: reason_obj
                                .detail
                                .unwrap_or_else(|| "level 2 is not provable".to_string()),
                            system: Some(system_name.clone()),
                            path: Some(nod_domain::config_layer::ConfigPath::option(path.clone())),
                        })
                    }
                    _ => {}
                }
            }
        }
    }
    for id in &changed_id_set {
        let Some(document) = revision_set.get(id) else {
            continue;
        };
        if document.op != IntentOp::ExcludeModule {
            continue;
        }
        let Some(module) = &document.module else {
            continue;
        };
        for system_name in &document.scope.systems {
            let Some(system) = systems_by_name.get(system_name) else {
                blocking.push(failure(
                    "config.system_not_found",
                    format!("system `{system_name}` was not discovered at the revision"),
                    Some(system_name),
                ));
                continue;
            };
            let graph_query = SurfaceQuery::ModuleGraph {
                modules: vec![module.clone()],
            };
            let q_result = bounded_query(
                surface.query(&revision_source, system, &graph_query, &env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await;
            let v_result = bounded_query(
                surface.query_base_view(&revision_source, system, &graph_query, &env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await;
            let extract =
                |result: Result<Observation, NodError>| -> Result<Option<(bool, bool)>, ()> {
                    match result {
                        Ok(Observation::ModuleGraph(graph)) => Ok(graph
                            .entries
                            .into_iter()
                            .find(|entry| entry.module == *module)
                            .map(|entry| (entry.present, entry.disabled))),
                        _ => Err(()),
                    }
                };
            match (extract(q_result), extract(v_result)) {
                (Ok(Some((true, true))), Ok(Some((true, false)))) => {}
                (Ok(_), Ok(_)) => blocking.push(failure(
                    reason::EXCLUSION_INEFFECTIVE,
                    format!(
                        "exclusion `{}` is not effective at the revision",
                        module.path
                    ),
                    Some(system_name),
                )),
                _ => blocking.push(failure(
                    reason::MODULE_GRAPH_UNAVAILABLE,
                    "module graph is unavailable at the revision or base view",
                    Some(system_name),
                )),
            }
        }
    }

    // I2: changed target paths unchanged on discovered systems outside S.
    if !changed_paths.is_empty() {
        for system in &systems_sorted {
            if in_scope.contains(&system.name) {
                continue;
            }
            for path in &changed_paths {
                let revision_obs = query_option(
                    surface.as_ref(),
                    &revision_source,
                    system,
                    path,
                    &env,
                    false,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await;
                let base_obs = query_option(
                    surface.as_ref(),
                    &base_source,
                    system,
                    path,
                    &env,
                    false,
                    deadline,
                    service.limits.query_timeout_secs,
                )
                .await;
                match (base_obs, revision_obs) {
                    (Ok((_, base_obs)), Ok((_, revision_obs))) => {
                        let change = nod_domain::config_layer::derive_change(
                            Some(&base_obs),
                            Some(&revision_obs),
                            true,
                            true,
                        );
                        if change.is_change() {
                            blocking.push(ProofFailure {
                                code: "changed_out_of_scope".to_string(),
                                detail: format!(
                                    "path `{}` changed on out-of-scope system `{}`",
                                    path.display_dotted(),
                                    system.name
                                ),
                                system: Some(system.name.clone()),
                                path: Some(nod_domain::config_layer::ConfigPath::option(
                                    path.clone(),
                                )),
                            });
                        }
                    }
                    (Err(error), _) => blocking.push(failure_from_error(
                        &error,
                        reason::BASE_EVALUATION_FAILED,
                        Some(&system.name),
                    )),
                    (_, Err(error)) => blocking.push(failure_from_error(
                        &error,
                        reason::CANDIDATE_EVALUATION_FAILED,
                        Some(&system.name),
                    )),
                }
            }
        }
    }

    // Level 4: every discovered system at the revision.
    let mut revision_drvs: BTreeMap<String, Option<String>> = BTreeMap::new();
    for system in &systems_sorted {
        match query_closure(
            surface.as_ref(),
            &revision_source,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await
        {
            Ok(observation) => {
                revision_drvs.insert(system.name.clone(), observation.drv_path.clone());
                if observation.evaluation_failed || observation.drv_path.is_none() {
                    blocking.push(failure(
                        reason::CLOSURE_EVALUATION_FAILED,
                        "toplevel closure did not evaluate at the revision",
                        Some(&system.name),
                    ));
                }
                for assertion in &observation.failed_assertions {
                    blocking.push(failure(
                        reason::ASSERTION_FAILED,
                        assertion.clone(),
                        Some(&system.name),
                    ));
                }
            }
            Err(reason_obj) => {
                revision_drvs.insert(system.name.clone(), None);
                blocking.push(failure(
                    &reason_obj.code,
                    reason_obj
                        .detail
                        .unwrap_or_else(|| "toplevel closure query failed".to_string()),
                    Some(&system.name),
                ));
            }
        }
    }

    // I3: four evaluations B, C, V_B, V_C for every system outside S.
    let mut attributions: BTreeMap<String, ClosureAttribution> = BTreeMap::new();
    let mut diffs: BTreeMap<String, SystemDerivationDiff> = BTreeMap::new();
    for system in &systems_sorted {
        if in_scope.contains(&system.name) {
            attributions.insert(system.name.clone(), ClosureAttribution::Unchanged);
            continue;
        }
        let c = revision_drvs
            .get(&system.name)
            .cloned()
            .flatten()
            .map(Some)
            .ok_or_else(|| ProofReason::new(reason::CLOSURE_EVALUATION_FAILED));
        let b = gate_closure_drv(
            surface.as_ref(),
            &base_source,
            system,
            &env,
            false,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let v_b = gate_closure_drv(
            surface.as_ref(),
            &base_source,
            system,
            &env,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let v_c = gate_closure_drv(
            surface.as_ref(),
            &revision_source,
            system,
            &env,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let (b, c, v_b, v_c) = match (b, c, v_b, v_c) {
            (Ok(b), Ok(c), Ok(v_b), Ok(v_c)) => (b, c, v_b, v_c),
            (b, c, v_b, v_c) => {
                let reason_obj = [b.err(), c.err(), v_b.err(), v_c.err()]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or_else(|| ProofReason::new(reason::CLOSURE_EVALUATION_FAILED));
                blocking.push(failure(
                    &reason_obj.code,
                    format!("I3 evaluation failed on `{}`", system.name),
                    Some(&system.name),
                ));
                attributions.insert(
                    system.name.clone(),
                    ClosureAttribution::Unevaluated(reason_obj),
                );
                continue;
            }
        };
        let (Some(b), Some(c), Some(v_b), Some(v_c)) = (b, c, v_b, v_c) else {
            let reason_obj = ProofReason::new(reason::CLOSURE_EVALUATION_FAILED);
            blocking.push(failure(
                &reason_obj.code,
                format!("I3 evaluation returned no drvPath on `{}`", system.name),
                Some(&system.name),
            ));
            attributions.insert(
                system.name.clone(),
                ClosureAttribution::Unevaluated(reason_obj),
            );
            continue;
        };
        if b == c {
            attributions.insert(system.name.clone(), ClosureAttribution::Unchanged);
            continue;
        }
        let base_to_revision = derivation_diff_for(
            service,
            Some(&b),
            Some(&c),
            Some(&base_source),
            Some(&revision_source),
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        diffs.insert(system.name.clone(), base_to_revision.clone());
        if v_b == v_c {
            let attribution = ClosureAttribution::CrossSystemReference;
            if !accept_cross.contains(&system.name) {
                blocking.push(failure(
                    reason::CROSS_SYSTEM_UNACCEPTED,
                    format!(
                        "system `{}` closure changed via cross-system reference ({})",
                        system.name,
                        base_to_revision.detail_redacted()
                    ),
                    Some(&system.name),
                ));
            }
            attributions.insert(system.name.clone(), attribution);
            continue;
        }
        let control_diff = derivation_diff_for(
            service,
            Some(&v_b),
            Some(&v_c),
            Some(&base_source),
            Some(&revision_source),
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let attribution = match &control_diff {
            SystemDerivationDiff::SourceCouplingOnly => ClosureAttribution::SourceCoupling,
            SystemDerivationDiff::Changed { .. } => {
                if root_causes_covered(&base_to_revision, &control_diff) {
                    ClosureAttribution::HandChange
                } else {
                    if !accept_cross.contains(&system.name) {
                        blocking.push(failure(
                            reason::CROSS_SYSTEM_UNACCEPTED,
                            format!(
                                "system `{}` has mixed hand/intent closure changes not covered by the hand change ({})",
                                system.name,
                                base_to_revision.detail_redacted()
                            ),
                            Some(&system.name),
                        ));
                    }
                    ClosureAttribution::UnintendedEffect
                }
            }
            SystemDerivationDiff::Unprovable { reason: reason_obj } => {
                blocking.push(failure(
                    &reason_obj.code,
                    format!("I3 attribution on `{}` is unprovable", system.name),
                    Some(&system.name),
                ));
                ClosureAttribution::Unevaluated(reason_obj.clone())
            }
            SystemDerivationDiff::Equal => ClosureAttribution::HandChange,
        };
        attributions.insert(system.name.clone(), attribution);
    }

    // Drift findings on the revision (blocking unless accepted).
    let drift = compute_full_drift(
        service,
        surface.as_ref(),
        &revision_source,
        &systems_by_name,
        &env,
        deadline,
        &revision_set,
        request.inventory.as_deref(),
    )
    .await
    .unwrap_or_default();
    if !drift.is_empty() && !request.accept_drift {
        blocking.push(failure(
            reason::DRIFT_UNACCEPTED,
            format!(
                "{} drift finding(s) on the revision; pass accept_drift to continue",
                drift.len()
            ),
            None,
        ));
    }

    let decision = GateDecision {
        required: vec![
            "schema_syntax".to_string(),
            "structural".to_string(),
            "value_paired".to_string(),
            "isolation_target_path".to_string(),
            "full_systems".to_string(),
            "isolation_closure".to_string(),
            "drift_findings".to_string(),
        ],
        satisfied: blocking.is_empty(),
        blocking,
    };

    let system_records: Vec<GateSystemRecord> = systems_sorted
        .iter()
        .map(|system| GateSystemRecord {
            system: system.name.clone(),
            drv_path: revision_drvs.get(&system.name).cloned().flatten(),
            in_scope: in_scope.contains(&system.name),
            attribution: attributions
                .get(&system.name)
                .cloned()
                .unwrap_or(ClosureAttribution::Unchanged),
        })
        .collect();
    let system_reports: Vec<GateSystemReport> = systems_sorted
        .iter()
        .map(|system| GateSystemReport {
            system: system.name.clone(),
            drv_path: revision_drvs.get(&system.name).cloned().flatten(),
            in_scope: in_scope.contains(&system.name),
            attribution: attributions
                .get(&system.name)
                .cloned()
                .unwrap_or(ClosureAttribution::Unchanged),
            derivation_diff: diffs.get(&system.name).cloned(),
        })
        .collect();

    let lock_digest = service
        .source_fetch
        .lock_digest(&revision_source)
        .await
        .unwrap_or_else(|_| "none".to_string());
    let environment_digest = environment_digest(&env);
    let intent_set_digest = intent_set_digest(&revision_set);
    let record = GateRecord {
        schema_version: GATE_SCHEMA_VERSION,
        base_commit: base_commit.clone(),
        base_tree: base_source.tree.clone().unwrap_or_default(),
        revision_commit: revision_commit.clone(),
        revision_tree: revision_source.tree.clone().unwrap_or_default(),
        loader_version: loader_version.clone(),
        loader_digest: loader_digest.clone(),
        lock_digest: lock_digest.clone(),
        environment_digest: environment_digest.clone(),
        intent_set_digest: intent_set_digest.clone(),
        changed_ids: changed_ids.clone(),
        in_scope_systems: in_scope_systems.clone(),
        systems: system_records,
        accepts: accepts.clone(),
        decision: decision.clone(),
        created: now(),
        actor: request.actor.clone(),
        gate_digest: String::new(),
    }
    .stamped();

    let mut recorded = false;
    let mut gate_digest = None;
    if decision.satisfied {
        let store = service.evidence_store().ok_or_else(|| {
            ApiError::from(NodError::config_layer(
                "config.repository_unsupported",
                "no evidence store adapter is bound for gate records",
            ))
        })?;
        store.put_gate(repo, &record).await?;
        recorded = true;
        gate_digest = Some(record.gate_digest.clone());
    }
    Ok(GateReport {
        schema_version: GATE_SCHEMA_VERSION,
        gate_digest,
        recorded,
        base_commit: record.base_commit,
        base_tree: record.base_tree,
        revision_commit: record.revision_commit,
        revision_tree: record.revision_tree,
        loader_version,
        loader_digest,
        lock_digest,
        environment_digest,
        intent_set_digest,
        changed_ids,
        in_scope_systems,
        systems: system_reports,
        accepts,
        drift,
        decision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_drv_diff::{DerivationRootCause, RootCauseKind};

    fn cause(fields: &[&str]) -> DerivationRootCause {
        DerivationRootCause {
            derivation: "pkg".into(),
            drv_path: "/nix/store/a.drv".into(),
            fields: fields.iter().map(|field| field.to_string()).collect(),
            kind: RootCauseKind::Content,
        }
    }

    fn changed(fields: &[&str]) -> SystemDerivationDiff {
        SystemDerivationDiff::Changed {
            root_causes: vec![cause(fields)],
            dependency_paths: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn coverage_truth_table_matches_e12() {
        assert!(root_causes_covered(
            &SystemDerivationDiff::Equal,
            &changed(&["env:A"])
        ));
        assert!(root_causes_covered(
            &SystemDerivationDiff::SourceCouplingOnly,
            &changed(&["env:A"])
        ));
        assert!(root_causes_covered(
            &changed(&["env:A"]),
            &changed(&["env:A"])
        ));
        assert!(root_causes_covered(
            &changed(&["env:A"]),
            &SystemDerivationDiff::Changed {
                root_causes: vec![DerivationRootCause {
                    derivation: "pkg".into(),
                    drv_path: "/nix/store/a.drv".into(),
                    fields: vec!["env:A".into(), "env:B".into()],
                    kind: RootCauseKind::Content,
                }],
                dependency_paths: Vec::new(),
                truncated: false,
            }
        ));
        assert!(!root_causes_covered(
            &changed(&["env:A"]),
            &changed(&["env:B"])
        ));
        assert!(!root_causes_covered(
            &SystemDerivationDiff::Unprovable {
                reason: ProofReason::new(reason::DERIVATION_UNAVAILABLE),
            },
            &changed(&["env:A"])
        ));
        assert!(root_causes_covered(
            &changed(&["env:A"]),
            &SystemDerivationDiff::SourceCouplingOnly
        ));
    }
}
