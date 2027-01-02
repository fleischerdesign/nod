//! `config_check` use case: read-only paired base/candidate evaluation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, build_coverage, normalize_observation, reason_from_error, ConfigLayerService,
    RawAccumulator,
};
use crate::contract::ApiError;
use crate::selection::TargetSelection;
use crate::use_cases::config_brings::{
    apply_alternative_comparisons, direct_paths_for_system, option_brings_for_system,
    preference_from_observations, prefetch_target_observations,
};
use crate::use_cases::config_support::{derivation_diff_for, query_closure};
use nod_domain::config_brings::{BringsReport, BringsResult, RepoAlternative, SystemBringsReport};
use nod_domain::config_drv_diff::SystemDerivationDiff;
use nod_domain::config_intent::{
    attribute_closure, check_claims, drift_findings, expected_markers, intent_set_delta,
    is_reserved_path, validate_document, verify_add_preserved, ClosureAttribution, Collection,
    DriftFinding, IntentDocument, IntentId, IntentOp, IntentSet, IntentValue, ModuleRef, Selector,
};
use nod_domain::config_layer::{
    reason, BaseViewSummary, ChangeKind, CheckDepth, CheckReport, CheckStatus, ConfigPath,
    ConfigPathKind, DerivedState, EvalEnvironment, EvalLimits, FullSystemReport, ModuleGraphEntry,
    Observation, ObservationSummary, OptionDescriptor, OptionPath, PackageValueObservation,
    PathChange, ProofFailure, ProofLevels, ProofReason, ProofResult, RawDetail, SourceState,
    SourceSummary, SurfaceCapabilities, SurfaceQuery, SystemCheckReport, SystemRef,
    UntrackedSummary, CONFIG_LAYER_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::ports::config_layer::SurfaceAdapterPort;

/// Request for `config_check`.
pub struct CheckRequest {
    /// Repository/flake root.
    pub repo: PathBuf,
    /// Base revision (defaults to `HEAD`).
    pub base: Option<String>,
    /// Requested surface id.
    pub surface: Option<String>,
    /// Optional explicit target system (`--on`).
    pub system: Option<String>,
    /// Requested option paths filter.
    pub paths: Vec<OptionPath>,
    /// Include redacted raw detail.
    pub raw: bool,
    /// Check depth (`interactive` CFG-2 default or `full` CFG-3).
    pub depth: CheckDepth,
    /// Optional pre-write base source override (proposal P snapshot).
    pub base_source: Option<SourceState>,
    /// Optional resolved in-scope systems (proposal scope, full depth).
    pub scope_systems: Option<Vec<String>>,
    /// Optional fleet inventory for selector drift resolution (CFG-4b C18).
    pub inventory: Option<Vec<HostEntity>>,
    /// CFG-4d: include in-scope brings (requires full depth).
    pub brings: bool,
    /// CFG-4d: opt-in alternative comparison (requires brings).
    pub compare_alternatives: bool,
}

struct EvaluatedPath {
    change: PathChange,
    base_failed_reason: Option<ProofReason>,
    candidate_failed_reason: Option<ProofReason>,
}

struct SystemOutcome {
    system: SystemRef,
    candidate_present: bool,
    base_failed_reason: Option<ProofReason>,
    candidate_failed_reason: Option<ProofReason>,
    status: CheckStatus,
    structural: ProofResult,
    value_paired: ProofResult,
    schema_syntax: ProofResult,
    paths: Vec<EvaluatedPath>,
    raw_accumulator: RawAccumulator,
    base_view_used: bool,
}

fn raw_from_error(error: &NodError) -> Option<RawDetail> {
    if let NodError::ConfigLayer { code, detail } = error {
        if code == "config.evaluation_failed" {
            return Some(RawDetail {
                text: detail.clone(),
                redacted: true,
                truncated: false,
                omitted_reason: None,
            });
        }
    }
    None
}

fn option_query(path: &OptionPath) -> SurfaceQuery {
    SurfaceQuery::Option {
        path: path.clone(),
        include_descriptor: true,
        include_definitions: true,
    }
}

fn merge_reasons(reasons: &[ProofReason], fallback: &str) -> ProofReason {
    reasons
        .first()
        .cloned()
        .unwrap_or_else(|| ProofReason::new(fallback))
}

fn same_path(left: &ConfigPath, right: &ConfigPath) -> bool {
    left.kind == right.kind && left.option == right.option && left.below == right.below
}

#[allow(clippy::too_many_arguments)]
async fn query_raw_observation(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    query: &SurfaceQuery,
    env: &EvalEnvironment,
    raw: bool,
    deadline: Instant,
    limits: &EvalLimits,
) -> Result<
    (
        Option<OptionDescriptor>,
        Option<ObservationSummary>,
        Option<RawDetail>,
    ),
    NodError,
> {
    let observation = bounded_query(
        surface.query(source, system, query, env, raw),
        deadline,
        limits.query_timeout_secs,
    )
    .await?;
    match observation {
        Observation::Option {
            descriptor,
            mut observation,
            raw,
        } => {
            normalize_observation(&mut observation);
            Ok((descriptor, Some(observation), raw))
        }
        _ => Err(NodError::config_layer(
            "config.invalid_result",
            "adapter returned a non-option observation for an option query",
        )),
    }
}

async fn inventory_paths(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    env: &EvalEnvironment,
    deadline: Instant,
    limits: &EvalLimits,
) -> Result<(Vec<OptionPath>, Option<RawDetail>), NodError> {
    let observation = bounded_query(
        surface.query(
            source,
            system,
            &SurfaceQuery::OptionInventory {
                under: None,
                include_values: false,
            },
            env,
            false,
        ),
        deadline,
        limits.query_timeout_secs,
    )
    .await?;
    match observation {
        Observation::Inventory { paths, raw, .. } => Ok((paths, raw)),
        _ => Err(NodError::config_layer(
            "config.invalid_result",
            "adapter returned a non-inventory observation for an inventory query",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_system(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    candidate_source: &SourceState,
    base_source: &SourceState,
    candidate_ref: Option<&SystemRef>,
    base_ref: Option<&SystemRef>,
    env: &EvalEnvironment,
    capabilities: SurfaceCapabilities,
    paths_filter: &[OptionPath],
    base_discovery_failed: bool,
    raw: bool,
    deadline: Instant,
    requested_found: &mut bool,
) -> Result<SystemOutcome, ApiError> {
    let system = candidate_ref
        .or(base_ref)
        .expect("discovered system has a reference")
        .clone();
    let limits = &service.limits;
    let mut raw_acc = RawAccumulator::default();
    let mut base_failed = base_discovery_failed || base_ref.is_none();
    let mut base_failed_reason =
        base_failed.then(|| ProofReason::new(reason::BASE_EVALUATION_FAILED));
    let mut candidate_failed_reason: Option<ProofReason> = None;
    let mut base_view_used = false;
    if candidate_ref.is_none() {
        candidate_failed_reason = Some(ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED));
    }

    let mut paths: Vec<ConfigPath> = Vec::new();
    if !paths_filter.is_empty() {
        paths = paths_filter
            .iter()
            .cloned()
            .map(ConfigPath::option)
            .collect();
    } else if let Some(candidate_sys) = candidate_ref {
        match inventory_paths(
            surface,
            candidate_source,
            candidate_sys,
            env,
            deadline,
            limits,
        )
        .await
        {
            Ok((inv_paths, raw_detail)) => {
                if raw {
                    raw_acc.push(raw_detail);
                }
                for path in inv_paths {
                    paths.push(ConfigPath::option(path));
                }
            }
            Err(error) => {
                if raw {
                    raw_acc.push(raw_from_error(&error));
                }
                candidate_failed_reason = Some(reason_from_error(
                    &error,
                    reason::CANDIDATE_EVALUATION_FAILED,
                ));
            }
        }
        if candidate_failed_reason.is_none() && !base_failed {
            if let Some(base_sys) = base_ref {
                match inventory_paths(surface, base_source, base_sys, env, deadline, limits).await {
                    Ok((inv_paths, _)) => {
                        for path in inv_paths {
                            let config_path = ConfigPath::option(path);
                            if !paths
                                .iter()
                                .any(|existing| same_path(existing, &config_path))
                            {
                                paths.push(config_path);
                            }
                        }
                    }
                    Err(error) => {
                        if raw {
                            raw_acc.push(raw_from_error(&error));
                        }
                        base_failed = true;
                        base_failed_reason =
                            Some(reason_from_error(&error, reason::BASE_EVALUATION_FAILED));
                    }
                }
            }
        }
    }
    paths.sort_by(|left, right| {
        left.option
            .cmp(&right.option)
            .then_with(|| left.below.cmp(&right.below))
    });
    paths.dedup_by(|left, right| same_path(left, right));

    let mut evaluated: Vec<EvaluatedPath> = Vec::new();
    if let Some(candidate_sys) = candidate_ref {
        for config_path in paths {
            let query = option_query(&config_path.option);
            let mut candidate_failed_here: Option<ProofReason> = None;
            let mut candidate_descriptor: Option<OptionDescriptor> = None;
            let mut candidate_observation: Option<ObservationSummary> = None;
            if candidate_failed_reason.is_none() {
                match query_raw_observation(
                    surface,
                    candidate_source,
                    candidate_sys,
                    &query,
                    env,
                    raw,
                    deadline,
                    limits,
                )
                .await
                {
                    Ok((descriptor, observation, raw_detail)) => {
                        candidate_descriptor = descriptor;
                        candidate_observation = observation;
                        if raw {
                            raw_acc.push(raw_detail);
                        }
                    }
                    Err(error) => {
                        if raw {
                            raw_acc.push(raw_from_error(&error));
                        }
                        let reason_obj =
                            reason_from_error(&error, reason::CANDIDATE_EVALUATION_FAILED);
                        candidate_failed_reason = Some(reason_obj.clone());
                        candidate_failed_here = Some(reason_obj);
                    }
                }
            } else {
                candidate_failed_here = candidate_failed_reason.clone();
            }

            let mut base_failed_here = base_failed;
            let mut base_failed_reason_here = base_failed_reason.clone();
            let mut base_descriptor: Option<OptionDescriptor> = None;
            let mut base_observation: Option<ObservationSummary> = None;
            if !base_failed_here {
                if let Some(base_sys) = base_ref {
                    match query_raw_observation(
                        surface,
                        base_source,
                        base_sys,
                        &query,
                        env,
                        false,
                        deadline,
                        limits,
                    )
                    .await
                    {
                        Ok((descriptor, observation, _)) => {
                            base_descriptor = descriptor;
                            base_observation = observation;
                        }
                        Err(error) => {
                            if raw {
                                raw_acc.push(raw_from_error(&error));
                            }
                            let reason_obj =
                                reason_from_error(&error, reason::BASE_EVALUATION_FAILED);
                            base_failed = true;
                            base_failed_here = true;
                            base_failed_reason = Some(reason_obj.clone());
                            base_failed_reason_here = Some(reason_obj);
                        }
                    }
                }
            }

            let descriptor = candidate_descriptor
                .clone()
                .or_else(|| base_descriptor.clone());
            let exists = descriptor.is_some();
            if exists && !paths_filter.is_empty() {
                *requested_found = true;
            }

            if let Some(reason_obj) = candidate_failed_here {
                evaluated.push(EvaluatedPath {
                    change: PathChange {
                        path: config_path,
                        descriptor,
                        state: DerivedState::Unprovable {
                            reason: reason_obj.clone(),
                        },
                        change: ChangeKind::Unknown,
                        base: base_observation,
                        candidate: candidate_observation,
                    },
                    base_failed_reason: base_failed_reason_here,
                    candidate_failed_reason: Some(reason_obj),
                });
                break;
            }
            if !exists {
                if paths_filter.is_empty() {
                    continue;
                }
                evaluated.push(EvaluatedPath {
                    change: PathChange {
                        path: config_path,
                        descriptor: None,
                        state: DerivedState::unprovable(reason::OPTION_NOT_DECLARED),
                        change: ChangeKind::Unknown,
                        base: None,
                        candidate: None,
                    },
                    base_failed_reason: base_failed_reason_here,
                    candidate_failed_reason: None,
                });
                continue;
            }

            let Some(candidate_obs) = candidate_observation.as_ref() else {
                let reason_obj = candidate_failed_reason
                    .clone()
                    .unwrap_or_else(|| ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED));
                evaluated.push(EvaluatedPath {
                    change: PathChange {
                        path: config_path,
                        descriptor,
                        state: DerivedState::Unprovable {
                            reason: reason_obj.clone(),
                        },
                        change: ChangeKind::Unknown,
                        base: base_observation,
                        candidate: None,
                    },
                    base_failed_reason: base_failed_reason_here,
                    candidate_failed_reason: Some(reason_obj),
                });
                continue;
            };

            let mut base_view_obs: Option<ObservationSummary> = None;
            let mut base_view_available = false;
            if capabilities.base_view && !base_failed_here {
                match bounded_query(
                    surface.query_base_view(candidate_source, candidate_sys, &query, env, false),
                    deadline,
                    limits.query_timeout_secs,
                )
                .await
                {
                    Ok(Observation::Option {
                        mut observation, ..
                    }) => {
                        normalize_observation(&mut observation);
                        base_view_obs = Some(observation);
                        base_view_available = true;
                        base_view_used = true;
                    }
                    Ok(_) => {
                        return Err(ApiError::from(NodError::config_layer(
                            "config.invalid_result",
                            "adapter returned a non-option observation for a base-view query",
                        )));
                    }
                    Err(error) => {
                        if raw {
                            raw_acc.push(raw_from_error(&error));
                        }
                    }
                }
            }

            let base_obs = base_observation.as_ref();
            let state =
                nod_domain::config_layer::derive_state(&nod_domain::config_layer::StateInput {
                    candidate: candidate_obs,
                    base: base_obs,
                    candidate_base_view: base_view_obs.as_ref(),
                    descriptor: descriptor.as_ref(),
                    paired: true,
                    base_view_available,
                    value_path: false,
                    base_evaluation_failed: base_failed_here,
                    candidate_evaluation_failed: false,
                });
            let base_known = !base_failed_here && base_ref.is_some();
            let change_kind = nod_domain::config_layer::derive_change(
                base_obs,
                Some(candidate_obs),
                base_known,
                true,
            );
            evaluated.push(EvaluatedPath {
                change: PathChange {
                    path: config_path,
                    descriptor,
                    state,
                    change: change_kind,
                    base: base_observation,
                    candidate: candidate_observation,
                },
                base_failed_reason: base_failed_reason_here,
                candidate_failed_reason: candidate_failed_here,
            });
        }
    }

    let mut failures: Vec<ProofFailure> = Vec::new();
    let mut unprovable_reasons: Vec<ProofReason> = Vec::new();
    for evaluated_path in &evaluated {
        match &evaluated_path.change.state {
            DerivedState::Conflicting { files } => failures.push(ProofFailure {
                code: reason::CONFLICTING_DEFINITIONS.to_string(),
                detail: if files.is_empty() {
                    "conflicting definitions at the same winning priority".to_string()
                } else {
                    format!("conflicting definitions: {}", files.join(", "))
                },
                system: Some(system.name.clone()),
                path: Some(evaluated_path.change.path.clone()),
            }),
            DerivedState::Invalid { type_name } => failures.push(ProofFailure {
                code: reason::INVALID_TYPE.to_string(),
                detail: format!("type mismatch for {type_name}"),
                system: Some(system.name.clone()),
                path: Some(evaluated_path.change.path.clone()),
            }),
            DerivedState::Shadowed { files, priority } => failures.push(ProofFailure {
                code: "shadowed".to_string(),
                detail: format!(
                    "nod definition shadowed by hand definition (priority {:?}): {}",
                    priority,
                    files.join(", ")
                ),
                system: Some(system.name.clone()),
                path: Some(evaluated_path.change.path.clone()),
            }),
            DerivedState::Unprovable { reason: reason_obj } => {
                unprovable_reasons.push(reason_obj.clone());
            }
            _ => {}
        }
        if let Some(reason_obj) = &evaluated_path.candidate_failed_reason {
            if !unprovable_reasons.contains(reason_obj) {
                unprovable_reasons.push(reason_obj.clone());
            }
        }
        if let Some(reason_obj) = &evaluated_path.base_failed_reason {
            if !unprovable_reasons.contains(reason_obj) {
                unprovable_reasons.push(reason_obj.clone());
            }
        }
    }
    if let Some(reason_obj) = &candidate_failed_reason {
        if !unprovable_reasons.contains(reason_obj) {
            unprovable_reasons.push(reason_obj.clone());
        }
    }
    if let Some(reason_obj) = &base_failed_reason {
        if !unprovable_reasons.contains(reason_obj) {
            unprovable_reasons.push(reason_obj.clone());
        }
    }

    let value_paired = if !failures.is_empty() {
        ProofResult::Failed {
            failures: failures.clone(),
        }
    } else if !unprovable_reasons.is_empty() {
        ProofResult::Unprovable {
            reason: merge_reasons(&unprovable_reasons, reason::CANDIDATE_EVALUATION_FAILED),
        }
    } else {
        ProofResult::Proven
    };
    let schema_syntax = if let Some(reason_obj) = &candidate_failed_reason {
        ProofResult::NotEvaluated {
            reason: reason_obj.clone(),
        }
    } else if base_failed {
        ProofResult::NotEvaluated {
            reason: base_failed_reason
                .clone()
                .unwrap_or_else(|| ProofReason::new(reason::BASE_EVALUATION_FAILED)),
        }
    } else {
        ProofResult::Proven
    };
    let has_unprovable_state = evaluated
        .iter()
        .any(|path| path.change.state.is_unprovable());
    let has_failure_state = evaluated.iter().any(|path| path.change.state.is_failure());
    let status = if has_failure_state {
        CheckStatus::Failed
    } else if candidate_failed_reason.is_some()
        || base_failed
        || (paths_filter.is_empty() && evaluated.is_empty() && candidate_ref.is_none())
    {
        CheckStatus::NotEvaluated
    } else if has_unprovable_state {
        CheckStatus::Unprovable
    } else {
        CheckStatus::Proven
    };

    Ok(SystemOutcome {
        system,
        candidate_present: candidate_ref.is_some(),
        base_failed_reason,
        candidate_failed_reason,
        status,
        structural: ProofResult::not_evaluated(reason::NO_ANCHOR),
        value_paired,
        schema_syntax,
        paths: evaluated,
        raw_accumulator: raw_acc,
        base_view_used,
    })
}

/// Executes `config_check`.
pub async fn execute(
    service: &ConfigLayerService,
    request: CheckRequest,
) -> Result<CheckReport, ApiError> {
    let deadline = Instant::now() + Duration::from_secs(service.limits.total_timeout_secs.max(1));
    let surface = service.select_surface(request.surface.as_deref())?;
    let capabilities = surface.capabilities();
    let surface_id = surface.surface_id().to_string();

    let base_override = request.base_source.clone();
    let candidate_state = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let (base_commit, head) = if let Some(base) = &base_override {
        (base.snapshot.revision.clone(), String::new())
    } else {
        let base_input = request
            .base
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "HEAD".to_string());
        let base_commit = service
            .source_fetch
            .resolve_revision(&request.repo, &base_input)
            .await?;
        let head = service
            .source_fetch
            .head_revision(&request.repo)
            .await
            .unwrap_or_default()
            .unwrap_or_default();
        (base_commit, head)
    };

    if base_override.is_none() && !head.is_empty() && base_commit == head && !candidate_state.dirty
    {
        let mut base_state = candidate_state.clone();
        base_state.snapshot.revision = base_commit.clone();
        let coverage = build_coverage(
            &surface_id,
            surface.discovered_via(),
            capabilities,
            surface.unsupported_surfaces(),
            surface.coverage_limitations(),
        );
        let base_equal = ProofResult::not_evaluated(reason::BASE_EQUAL);
        let proof = ProofLevels {
            schema_syntax: base_equal.clone(),
            structural: base_equal.clone(),
            value_paired: base_equal.clone(),
            isolation_target_path: base_equal.clone(),
            isolation_closure: base_equal.clone(),
            full_systems: base_equal,
        };
        return Ok(CheckReport {
            schema_version: CONFIG_LAYER_SCHEMA_VERSION,
            status: CheckStatus::NoChanges,
            base: base_state.summary(),
            candidate: candidate_state.summary(),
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
            coverage,
            proof,
            systems: Vec::new(),
            drift: Vec::new(),
            brings: None,
        });
    }

    let env = match bounded_query(
        surface.eval_environment(&candidate_state),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await
    {
        Ok(env) => env,
        Err(error) => {
            if matches!(
                &error,
                NodError::ConfigLayer { code, .. } if code == "config.lock_unusable"
            ) {
                return Ok(lock_unusable_report(
                    service,
                    &surface,
                    &candidate_state,
                    &base_commit,
                    &request.repo,
                    capabilities,
                    &surface_id,
                ));
            }
            return Err(error.into());
        }
    };

    let base_state = if let Some(base) = base_override {
        base
    } else {
        let mut state = service
            .source_fetch
            .source_at_revision(&request.repo, &base_commit)
            .await?;
        state.snapshot.revision = base_commit.clone();
        state
    };

    let mut level0_failures: Vec<ProofFailure> = Vec::new();
    let mut full_intent_set: Option<IntentSet> = None;
    if request.depth == CheckDepth::Full {
        match service.read_intent_set(&candidate_state).await {
            Ok(set) => {
                let reserved = surface.reserved_prefixes();
                for document in set.iter().map(|(_, document)| document) {
                    if let Err(error) = validate_document(document) {
                        level0_failures.push(proof_failure_from_error(&error, None, None));
                    }
                    if let Some(path) = &document.path {
                        if is_reserved_path(path, &reserved) {
                            level0_failures.push(ProofFailure {
                                code: "config.reserved_path".to_string(),
                                detail: format!(
                                    "intent `{}` writes reserved path `{}`",
                                    document.id,
                                    path.display_dotted()
                                ),
                                system: None,
                                path: Some(ConfigPath::option(path.clone())),
                            });
                        }
                        if let Some(value) = &document.value {
                            if service
                                .redaction_rules()
                                .value_contains_secret_in_values(value.data())
                            {
                                level0_failures.push(ProofFailure {
                                    code: "config.secret_value_refused".to_string(),
                                    detail: format!(
                                        "intent `{}` value for `{}` looks secret",
                                        document.id,
                                        path.display_dotted()
                                    ),
                                    system: None,
                                    path: Some(ConfigPath::option(path.clone())),
                                });
                            }
                        }
                    }
                }
                if let Err(error) = check_claims(&set, &reserved) {
                    level0_failures.push(proof_failure_from_error(&error, None, None));
                }
                full_intent_set = Some(set);
            }
            Err(error) => {
                level0_failures.push(proof_failure_from_error(&error, None, None));
            }
        }
    }

    let candidate_systems = bounded_query(
        surface.discover_systems(&candidate_state, &env),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await?;
    if candidate_systems.is_empty() {
        return Err(ApiError::from(NodError::config_layer(
            "config.no_systems",
            "no systems were discovered on the selected surface",
        )));
    }
    let (base_systems, base_discovery_failed) = match bounded_query(
        surface.discover_systems(&base_state, &env),
        deadline,
        service.limits.query_timeout_secs,
    )
    .await
    {
        Ok(systems) => (systems, false),
        Err(_) => (Vec::new(), true),
    };

    let candidate_by_name: BTreeMap<String, SystemRef> = candidate_systems
        .into_iter()
        .map(|system| (system.name.clone(), system))
        .collect();
    let base_by_name: BTreeMap<String, SystemRef> = base_systems
        .into_iter()
        .map(|system| (system.name.clone(), system))
        .collect();
    let names: BTreeSet<String> = candidate_by_name
        .keys()
        .chain(base_by_name.keys())
        .cloned()
        .collect();

    if let Some(requested_system) = &request.system {
        if !names.contains(requested_system) {
            return Err(ApiError::from(NodError::config_layer(
                "config.system_not_found",
                format!("system '{requested_system}' was not discovered"),
            ))
            .with_details(json!({ "system": requested_system })));
        }
    }

    let full_scope: Vec<String> = if request.depth == CheckDepth::Full {
        let mut scope: Vec<String> = if let Some(list) = &request.scope_systems {
            list.clone()
        } else if let Some(single) = &request.system {
            vec![single.clone()]
        } else {
            names.iter().cloned().collect()
        };
        scope.sort();
        scope.dedup();
        for name in &scope {
            if !names.contains(name) {
                return Err(ApiError::from(NodError::config_layer(
                    "config.system_not_found",
                    format!("system '{name}' was not discovered"),
                ))
                .with_details(json!({ "system": name })));
            }
        }
        scope
    } else {
        Vec::new()
    };
    let full_scope_set: BTreeSet<String> = full_scope.iter().cloned().collect();

    let mut requested_found = false;
    let mut outcomes: Vec<SystemOutcome> = Vec::new();
    for name in &names {
        let outcome = evaluate_system(
            service,
            surface.as_ref(),
            &candidate_state,
            &base_state,
            candidate_by_name.get(name),
            base_by_name.get(name),
            &env,
            capabilities,
            &request.paths,
            base_discovery_failed,
            request.raw,
            deadline,
            &mut requested_found,
        )
        .await?;
        outcomes.push(outcome);
    }

    if !request.paths.is_empty() && !requested_found {
        let details = json!({
            "path": request.paths[0].segments(),
            "paths": request.paths.iter().map(|path| path.segments()).collect::<Vec<_>>(),
        });
        return Err(ApiError::from(NodError::config_layer(
            "config.option_not_found",
            format!(
                "option path `{}` was not found on any discovered system",
                request.paths[0].display_dotted()
            ),
        ))
        .with_details(details));
    }

    if request.depth == CheckDepth::Full {
        if let Some(intent_set) = &full_intent_set {
            let add_documents: Vec<IntentDocument> = intent_set
                .iter()
                .map(|(_, document)| document.clone())
                .filter(|document| {
                    document.op == IntentOp::Add
                        && matches!(
                            document.value,
                            Some(nod_domain::config_intent::IntentValue::Literal(_))
                        )
                        && document.path.is_some()
                })
                .collect();
            for outcome in &mut outcomes {
                let system_name = outcome.system.name.clone();
                for document in &add_documents {
                    if !document
                        .scope
                        .systems
                        .iter()
                        .any(|name| name == &system_name)
                    {
                        continue;
                    }
                    let Some(document_path) = document.path.as_ref() else {
                        continue;
                    };
                    let Some(evaluated) = outcome.paths.iter().find(|evaluated| {
                        evaluated.change.path.kind == ConfigPathKind::Option
                            && &evaluated.change.path.option == document_path
                    }) else {
                        continue;
                    };
                    let Some(candidate_obs) = evaluated.change.candidate.as_ref() else {
                        continue;
                    };
                    let Some(candidate_value) = candidate_obs.value.json_value() else {
                        continue;
                    };
                    let base_value = evaluated
                        .change
                        .base
                        .as_ref()
                        .and_then(|base| base.value.json_value())
                        .cloned();
                    let collection = match base_value.as_ref().or(Some(candidate_value)) {
                        Some(Value::Array(_)) => Collection::List,
                        Some(Value::Object(_)) => Collection::Attrs,
                        _ => Collection::None,
                    };
                    if !verify_add_preserved(base_value.as_ref(), candidate_value, collection) {
                        let failure = ProofFailure {
                            code: reason::ADD_DROPPED_BASE_ELEMENTS.to_string(),
                            detail: format!(
                                "add intent `{}` on `{}` dropped base elements or keys",
                                document.id,
                                document_path.display_dotted()
                            ),
                            system: Some(system_name.clone()),
                            path: Some(ConfigPath::option(document_path.clone())),
                        };
                        push_outcome_value_failure(outcome, failure);
                    }
                }
            }
        }
    }

    let (structural_global, structural_by_system) = if request.depth == CheckDepth::Full {
        evaluate_structural_full(
            service,
            surface.as_ref(),
            &candidate_state,
            &candidate_by_name,
            &env,
            capabilities,
            full_intent_set.as_ref(),
            deadline,
        )
        .await?
    } else {
        evaluate_structural(
            service,
            surface.as_ref(),
            &candidate_state,
            &candidate_by_name,
            &env,
            capabilities,
            deadline,
        )
        .await?
    };
    for outcome in &mut outcomes {
        outcome.structural = structural_by_system
            .get(&outcome.system.name)
            .cloned()
            .unwrap_or_else(|| ProofResult::not_evaluated(reason::NO_ANCHOR));
    }

    if request.depth == CheckDepth::Full {
        if let Some(intent_set) = &full_intent_set {
            let extra = evaluate_intent_level2(
                service,
                surface.as_ref(),
                &candidate_state,
                &candidate_by_name,
                &env,
                deadline,
                intent_set,
            )
            .await?;
            for outcome in &mut outcomes {
                if let Some(failures) = extra.get(&outcome.system.name) {
                    for failure in failures {
                        push_outcome_value_failure(outcome, failure.clone());
                    }
                }
            }
        }
    }
    let mut level2_failures = Vec::new();
    let mut level2_reasons = Vec::new();
    for outcome in &outcomes {
        match &outcome.value_paired {
            ProofResult::Failed { failures } => level2_failures.extend(failures.clone()),
            ProofResult::Unprovable { reason: reason_obj }
            | ProofResult::NotEvaluated { reason: reason_obj } => {
                if !level2_reasons.contains(reason_obj) {
                    level2_reasons.push(reason_obj.clone());
                }
            }
            ProofResult::Proven => {}
        }
    }
    let value_paired = if !level2_failures.is_empty() {
        ProofResult::Failed {
            failures: level2_failures,
        }
    } else if !level2_reasons.is_empty() {
        ProofResult::Unprovable {
            reason: merge_reasons(&level2_reasons, reason::CANDIDATE_EVALUATION_FAILED),
        }
    } else {
        ProofResult::Proven
    };

    let mut base_failure_reasons = Vec::new();
    let mut candidate_failure_reasons = Vec::new();
    for outcome in &outcomes {
        if let Some(reason_obj) = &outcome.base_failed_reason {
            if !base_failure_reasons.contains(reason_obj) {
                base_failure_reasons.push(reason_obj.clone());
            }
        }
        if let Some(reason_obj) = &outcome.candidate_failed_reason {
            if !candidate_failure_reasons.contains(reason_obj) {
                candidate_failure_reasons.push(reason_obj.clone());
            }
        }
    }
    let full = request.depth == CheckDepth::Full;
    let schema_syntax = if !level0_failures.is_empty() {
        ProofResult::Failed {
            failures: level0_failures.clone(),
        }
    } else if !base_failure_reasons.is_empty() {
        ProofResult::NotEvaluated {
            reason: merge_reasons(&base_failure_reasons, reason::BASE_EVALUATION_FAILED),
        }
    } else if !candidate_failure_reasons.is_empty() {
        ProofResult::NotEvaluated {
            reason: merge_reasons(
                &candidate_failure_reasons,
                reason::CANDIDATE_EVALUATION_FAILED,
            ),
        }
    } else {
        ProofResult::Proven
    };

    let mut closure_attributions: BTreeMap<String, ClosureAttribution> = BTreeMap::new();
    let mut derivation_diffs: BTreeMap<String, SystemDerivationDiff> = BTreeMap::new();
    let mut full_system_reports: BTreeMap<String, FullSystemReport> = BTreeMap::new();
    let mut full_system_proofs: BTreeMap<String, ProofResult> = BTreeMap::new();
    let mut cross_reference_seen = false;
    let (isolation_target_path, isolation_closure, full_systems) = if full {
        let mut isolation_target_path =
            evaluate_isolation_full(&request, &outcomes, &full_scope_set);
        if let Some(intent_set) = &full_intent_set {
            let extra = evaluate_exclusion_isolation(
                service,
                surface.as_ref(),
                &base_state,
                &candidate_state,
                &candidate_by_name,
                &full_scope_set,
                &env,
                deadline,
                intent_set,
            )
            .await?;
            if !extra.is_empty() {
                isolation_target_path = match isolation_target_path {
                    ProofResult::Failed { mut failures } => {
                        failures.extend(extra);
                        ProofResult::Failed { failures }
                    }
                    ProofResult::Proven
                    | ProofResult::Unprovable { .. }
                    | ProofResult::NotEvaluated { .. } => ProofResult::Failed { failures: extra },
                };
            }
        }
        let (isolation_closure, attributions, diffs) = evaluate_closure_isolation(
            service,
            surface.as_ref(),
            &base_state,
            &candidate_state,
            &candidate_by_name,
            &env,
            &full_scope_set,
            deadline,
            request.base_source.is_some(),
        )
        .await?;
        cross_reference_seen = attributions.iter().any(|(name, attribution)| {
            matches!(attribution, ClosureAttribution::CrossSystemReference)
                && diffs
                    .get(name)
                    .is_none_or(|diff| diff.dependency_paths().is_empty())
        });
        closure_attributions = attributions;
        derivation_diffs = diffs;
        let (full_systems, reports, proofs) = evaluate_level4(
            service,
            surface.as_ref(),
            &candidate_state,
            &candidate_by_name,
            &env,
            deadline,
        )
        .await?;
        full_system_reports = reports;
        full_system_proofs = proofs;
        (isolation_target_path, isolation_closure, full_systems)
    } else {
        (
            evaluate_isolation(&request, &outcomes),
            ProofResult::not_evaluated(reason::DEFERRED_CLOSURE_PROOF),
            ProofResult::not_evaluated(reason::LEVEL4_DEFERRED),
        )
    };
    let proof = ProofLevels {
        schema_syntax: schema_syntax.clone(),
        structural: structural_global,
        value_paired,
        isolation_target_path: isolation_target_path.clone(),
        isolation_closure: isolation_closure.clone(),
        full_systems: full_systems.clone(),
    };

    let brings_report = if full && request.brings {
        let base_intent_set = service.read_intent_set(&base_state).await.ok();
        let discovered_refs: Vec<SystemRef> = candidate_by_name.values().cloned().collect();
        Some(
            compute_brings_report(
                service,
                surface.as_ref(),
                &base_state,
                &candidate_state,
                &base_by_name,
                &candidate_by_name,
                &discovered_refs,
                base_intent_set.as_ref(),
                full_intent_set.as_ref(),
                request.scope_systems.as_deref(),
                request.system.as_deref(),
                &full_system_reports,
                &env,
                deadline,
                request.scope_systems.is_none(),
                request.compare_alternatives,
            )
            .await,
        )
    } else {
        None
    };

    let base_view_used = outcomes.iter().any(|outcome| outcome.base_view_used);
    let mut system_reports: Vec<SystemCheckReport> = Vec::new();
    for mut outcome in outcomes {
        let system_name = outcome.system.name.clone();
        let system_schema_syntax = if full && !level0_failures.is_empty() {
            ProofResult::Failed {
                failures: level0_failures.clone(),
            }
        } else {
            outcome.schema_syntax
        };
        let system_proof = ProofLevels {
            schema_syntax: system_schema_syntax,
            structural: outcome.structural,
            value_paired: outcome.value_paired,
            isolation_target_path: proof.isolation_target_path.clone(),
            isolation_closure: if full {
                isolation_closure.clone()
            } else {
                ProofResult::not_evaluated(reason::DEFERRED_CLOSURE_PROOF)
            },
            full_systems: if full {
                full_system_proofs
                    .get(&system_name)
                    .cloned()
                    .unwrap_or_else(|| ProofResult::not_evaluated(reason::LEVEL4_DEFERRED))
            } else {
                ProofResult::not_evaluated(reason::LEVEL4_DEFERRED)
            },
        };
        let mut changes: Vec<PathChange> = Vec::new();
        for evaluated_path in outcome.paths.drain(..) {
            let requested = !request.paths.is_empty();
            let state = &evaluated_path.change.state;
            let emit = requested
                || evaluated_path.change.change != ChangeKind::Unchanged
                || state.is_failure()
                || state.is_unprovable();
            if emit {
                changes.push(evaluated_path.change);
            }
        }
        changes.sort_by(|left, right| {
            left.path
                .option
                .cmp(&right.path.option)
                .then_with(|| left.path.below.cmp(&right.path.below))
        });
        let raw = if request.raw {
            outcome
                .raw_accumulator
                .finish(service.limits.raw_max_bytes as usize)
        } else {
            None
        };
        let status = system_status_from_changes(&changes, &system_proof, full);
        system_reports.push(SystemCheckReport {
            system: outcome.system,
            status,
            proof: system_proof,
            changes,
            raw,
            attribution: closure_attributions.get(&system_name).cloned(),
            derivation_diff: derivation_diffs.get(&system_name).cloned(),
            full_system: full_system_reports.get(&system_name).cloned(),
        });
    }
    system_reports.sort_by(|left, right| left.system.name.cmp(&right.system.name));

    let status = nod_domain::config_layer::overall_check_status(&proof, &system_reports);
    let mut coverage = build_coverage(
        &surface_id,
        surface.discovered_via(),
        capabilities,
        surface.unsupported_surfaces(),
        surface.coverage_limitations(),
    );
    if full {
        if request.brings {
            coverage
                .limitations
                .push(reason::BRINGS_DEFINITION_BEARING_ONLY.to_string());
            coverage
                .limitations
                .push(reason::BRINGS_VALUE_ONLY_CHANGES_NOT_LISTED.to_string());
            coverage
                .limitations
                .push(reason::BRINGS_SOURCE_COUPLING_FETCHED_ONLY.to_string());
            if request.compare_alternatives {
                coverage
                    .limitations
                    .push(reason::ALTERNATIVE_OUT_OF_SCOPE_NOT_EVALUATED.to_string());
            }
        } else {
            coverage
                .limitations
                .push(reason::OPTION_DIFF_NOT_REQUESTED.to_string());
        }
        if cross_reference_seen {
            coverage
                .limitations
                .push("cross_system_dependency_path_unavailable".to_string());
        }
        coverage.limitations.sort();
        coverage.limitations.dedup();
    }
    let drift = if request.depth == CheckDepth::Full {
        match &full_intent_set {
            Some(intent_set) => compute_full_drift(
                service,
                surface.as_ref(),
                &candidate_state,
                &candidate_by_name,
                &env,
                deadline,
                intent_set,
                request.inventory.as_deref(),
            )
            .await
            .unwrap_or_default(),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok(CheckReport {
        schema_version: CONFIG_LAYER_SCHEMA_VERSION,
        status,
        base: base_state.summary(),
        candidate: candidate_state.summary(),
        base_view: BaseViewSummary {
            available: capabilities.base_view,
            used: base_view_used,
            reason: if capabilities.base_view {
                None
            } else {
                Some("base_view_unavailable".to_string())
            },
        },
        environment: env,
        limits: service.limits.clone(),
        coverage,
        proof,
        systems: system_reports,
        drift,
        brings: brings_report,
    })
}

#[allow(clippy::too_many_arguments)]
async fn compute_brings_report(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    base_state: &SourceState,
    candidate_state: &SourceState,
    base_by_name: &BTreeMap<String, SystemRef>,
    candidate_by_name: &BTreeMap<String, SystemRef>,
    discovered_refs: &[SystemRef],
    base_intent_set: Option<&IntentSet>,
    candidate_intent_set: Option<&IntentSet>,
    scope_systems: Option<&[String]>,
    on_system: Option<&str>,
    full_system_reports: &BTreeMap<String, FullSystemReport>,
    env: &EvalEnvironment,
    deadline: Instant,
    compute_preference: bool,
    compare_alternatives: bool,
) -> BringsReport {
    let empty_set = IntentSet::new();
    let base_set = base_intent_set.unwrap_or(&empty_set);
    let candidate_set = candidate_intent_set.unwrap_or(&empty_set);
    let delta = intent_set_delta(base_set, candidate_set);
    let mut scope: BTreeSet<String> = match scope_systems {
        Some(systems) => systems.iter().cloned().collect(),
        None => delta.systems.iter().cloned().collect(),
    };
    if scope_systems.is_none() {
        if let Some(system) = on_system {
            scope.insert(system.to_string());
        }
    }
    let in_scope_systems: Vec<String> = scope.iter().cloned().collect();
    if in_scope_systems.is_empty() {
        return BringsReport {
            result: BringsResult::not_evaluated(reason::NO_INTENT_CHANGE),
            in_scope_systems: Vec::new(),
            systems: Vec::new(),
            preference: Vec::new(),
        };
    }
    let mut systems_reports: Vec<SystemBringsReport> = Vec::new();
    let mut first_unprovable: Option<ProofReason> = None;
    let mut first_not_evaluated: Option<ProofReason> = None;
    for name in &in_scope_systems {
        let mut result;
        let mut option_diff = None;
        let mut derivation_diff = None;
        match (base_by_name.get(name), candidate_by_name.get(name)) {
            (Some(base_ref), Some(candidate_ref)) => {
                let direct_paths =
                    direct_paths_for_system(base_set, candidate_set, &delta.ids, name);
                let (option_result, diff) = option_brings_for_system(
                    service,
                    surface,
                    base_state,
                    candidate_state,
                    base_ref,
                    candidate_ref,
                    env,
                    &direct_paths,
                    deadline,
                )
                .await;
                result = option_result;
                option_diff = diff;
                let timed_out = matches!(
                    &result,
                    BringsResult::NotEvaluated { reason } if reason.code == reason::TIMEOUT
                );
                if !timed_out {
                    let timeout = service.limits.closure_timeout_secs;
                    let q_drv = full_system_reports
                        .get(name)
                        .and_then(|report| report.drv_path.as_deref());
                    let mut p_timeout = false;
                    let p_drv = match query_closure(
                        surface, base_state, base_ref, env, false, false, deadline, timeout,
                    )
                    .await
                    {
                        Ok(observation) if !observation.evaluation_failed => observation.drv_path,
                        Err(reason_obj) if reason_obj.code == reason::TIMEOUT => {
                            p_timeout = true;
                            None
                        }
                        _ => None,
                    };
                    if p_timeout {
                        result = BringsResult::not_evaluated(reason::TIMEOUT);
                    } else {
                        derivation_diff = Some(
                            derivation_diff_for(
                                service,
                                p_drv.as_deref(),
                                q_drv,
                                Some(base_state),
                                Some(candidate_state),
                                deadline,
                                timeout,
                            )
                            .await,
                        );
                    }
                }
            }
            _ => {
                result = BringsResult::not_evaluated(reason::DEFINITION_INDEX_UNAVAILABLE);
            }
        }
        match &result {
            BringsResult::Unprovable { reason: reason_obj } if first_unprovable.is_none() => {
                first_unprovable = Some(reason_obj.clone());
            }
            BringsResult::NotEvaluated { reason: reason_obj } if first_not_evaluated.is_none() => {
                first_not_evaluated = Some(reason_obj.clone());
            }
            _ => {}
        }
        systems_reports.push(SystemBringsReport {
            system: name.clone(),
            result,
            option_diff,
            derivation_diff,
        });
    }
    let result = if let Some(reason_obj) = first_unprovable {
        BringsResult::Unprovable { reason: reason_obj }
    } else if let Some(reason_obj) = first_not_evaluated {
        BringsResult::NotEvaluated { reason: reason_obj }
    } else {
        BringsResult::Proven
    };
    let mut preference: Vec<RepoAlternative> = Vec::new();
    let mut target_scopes: BTreeMap<OptionPath, BTreeSet<String>> = BTreeMap::new();
    for id in &delta.ids {
        for document in base_set.get(id).into_iter().chain(candidate_set.get(id)) {
            let Some(path) = &document.path else {
                continue;
            };
            let systems: BTreeSet<String> = document
                .scope
                .systems
                .iter()
                .filter(|system| scope.contains(*system))
                .cloned()
                .collect();
            if !systems.is_empty() {
                target_scopes
                    .entry(path.clone())
                    .or_default()
                    .extend(systems);
            }
        }
    }
    if compute_preference {
        for (path, target_systems) in &target_scopes {
            let observations = prefetch_target_observations(
                service,
                surface,
                base_state,
                discovered_refs,
                target_systems,
                path,
                env,
                deadline,
                true,
            )
            .await;
            if let Some(finding) = preference_from_observations(
                service,
                surface,
                base_state,
                discovered_refs,
                target_systems,
                path,
                &observations,
                env,
                deadline,
            )
            .await
            {
                preference.push(finding);
            }
        }
        if compare_alternatives && !preference.is_empty() {
            apply_alternative_comparisons(
                service,
                surface,
                base_state,
                discovered_refs,
                &mut preference,
                &target_scopes,
                &systems_reports,
                env,
                deadline,
            )
            .await;
        }
    }
    BringsReport {
        result,
        in_scope_systems,
        systems: systems_reports,
        preference,
    }
}

fn system_status_from_changes(
    changes: &[PathChange],
    proof: &ProofLevels,
    full: bool,
) -> CheckStatus {
    if changes.iter().any(|change| change.state.is_failure()) {
        return CheckStatus::Failed;
    }
    if full {
        let results = [
            &proof.schema_syntax,
            &proof.structural,
            &proof.value_paired,
            &proof.isolation_target_path,
            &proof.isolation_closure,
            &proof.full_systems,
        ];
        for result in results {
            if matches!(result, ProofResult::Failed { .. }) {
                return CheckStatus::Failed;
            }
        }
        if matches!(proof.schema_syntax, ProofResult::NotEvaluated { .. }) {
            return CheckStatus::NotEvaluated;
        }
        for result in results {
            if matches!(result, ProofResult::Unprovable { .. }) {
                return CheckStatus::Unprovable;
            }
            if let ProofResult::NotEvaluated { reason } = result {
                if !matches!(
                    reason.code.as_str(),
                    "no_anchor"
                        | "no_out_of_scope_systems"
                        | "no_explicit_scope"
                        | "level4_deferred"
                ) {
                    return CheckStatus::NotEvaluated;
                }
            }
        }
        if changes.iter().any(|change| change.state.is_unprovable()) {
            return CheckStatus::Unprovable;
        }
        return CheckStatus::Proven;
    }
    if matches!(proof.schema_syntax, ProofResult::NotEvaluated { .. }) {
        return CheckStatus::NotEvaluated;
    }
    if changes.iter().any(|change| change.state.is_unprovable())
        || matches!(proof.value_paired, ProofResult::Unprovable { .. })
    {
        return CheckStatus::Unprovable;
    }
    if matches!(proof.value_paired, ProofResult::Failed { .. }) {
        return CheckStatus::Failed;
    }
    CheckStatus::Proven
}

fn proof_failure_from_error(
    error: &NodError,
    system: Option<&str>,
    path: Option<ConfigPath>,
) -> ProofFailure {
    let (code, detail) = match error {
        NodError::ConfigLayer { code, detail } => (code.clone(), detail.clone()),
        other => ("config.intent_invalid".to_string(), other.to_string()),
    };
    ProofFailure {
        code,
        detail,
        system: system.map(str::to_string),
        path,
    }
}

fn push_outcome_value_failure(outcome: &mut SystemOutcome, failure: ProofFailure) {
    let previous = std::mem::replace(&mut outcome.value_paired, ProofResult::Proven);
    outcome.value_paired = match previous {
        ProofResult::Proven => ProofResult::Failed {
            failures: vec![failure],
        },
        ProofResult::Failed { mut failures } => {
            failures.push(failure);
            ProofResult::Failed { failures }
        }
        ProofResult::Unprovable { reason } | ProofResult::NotEvaluated { reason } => {
            let previous_failure = ProofFailure {
                code: reason.code.clone(),
                detail: reason
                    .detail
                    .unwrap_or_else(|| "value proof was not proven".to_string()),
                system: failure.system.clone(),
                path: failure.path.clone(),
            };
            ProofResult::Failed {
                failures: vec![previous_failure, failure],
            }
        }
    };
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_structural_full(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    candidate_source: &SourceState,
    candidate_systems: &BTreeMap<String, SystemRef>,
    env: &EvalEnvironment,
    capabilities: SurfaceCapabilities,
    intent_set: Option<&IntentSet>,
    deadline: Instant,
) -> Result<(ProofResult, BTreeMap<String, ProofResult>), ApiError> {
    let mut by_system: BTreeMap<String, ProofResult> = BTreeMap::new();
    if !capabilities.structural_marker {
        for name in candidate_systems.keys() {
            by_system.insert(name.clone(), ProofResult::not_evaluated(reason::NO_ANCHOR));
        }
        return Ok((ProofResult::not_evaluated(reason::NO_ANCHOR), by_system));
    }
    let Some(intent_set) = intent_set else {
        let reason_obj = ProofReason::new(reason::INTENT_PARSE_FAILED);
        for name in candidate_systems.keys() {
            by_system.insert(
                name.clone(),
                ProofResult::NotEvaluated {
                    reason: reason_obj.clone(),
                },
            );
        }
        return Ok((ProofResult::NotEvaluated { reason: reason_obj }, by_system));
    };
    let mut present_count = 0usize;
    let mut absent_count = 0usize;
    let mut global_failures: Vec<ProofFailure> = Vec::new();
    let mut unprovable_reasons: Vec<ProofReason> = Vec::new();
    for (name, system) in candidate_systems {
        let loader = match bounded_query(
            surface.query(
                candidate_source,
                system,
                &SurfaceQuery::LoaderInfo,
                env,
                false,
            ),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::LoaderInfo(loader)) => loader,
            Ok(_) => {
                let failure = ProofFailure {
                    code: reason::MARKER_INVALID.to_string(),
                    detail: "adapter returned a non-loader observation".to_string(),
                    system: Some(name.clone()),
                    path: None,
                };
                global_failures.push(failure.clone());
                by_system.insert(
                    name.clone(),
                    ProofResult::Failed {
                        failures: vec![failure],
                    },
                );
                continue;
            }
            Err(error) => {
                if matches!(
                    &error,
                    NodError::ConfigLayer { code, .. } if code == "config.invalid_result"
                ) {
                    let failure = ProofFailure {
                        code: reason::MARKER_INVALID.to_string(),
                        detail: "anchor loader marker options are malformed".to_string(),
                        system: Some(name.clone()),
                        path: None,
                    };
                    global_failures.push(failure.clone());
                    by_system.insert(
                        name.clone(),
                        ProofResult::Failed {
                            failures: vec![failure],
                        },
                    );
                } else {
                    let reason_obj = reason_from_error(&error, reason::CANDIDATE_EVALUATION_FAILED);
                    if !unprovable_reasons.contains(&reason_obj) {
                        unprovable_reasons.push(reason_obj.clone());
                    }
                    by_system.insert(
                        name.clone(),
                        ProofResult::NotEvaluated { reason: reason_obj },
                    );
                }
                continue;
            }
        };
        if !loader.present {
            absent_count += 1;
            by_system.insert(name.clone(), ProofResult::not_evaluated(reason::NO_ANCHOR));
            continue;
        }
        present_count += 1;
        let mut system_failures: Vec<ProofFailure> = Vec::new();
        let mut system_unprovable: Option<ProofReason> = None;
        if !loader.digest_matches {
            if loader.digest.is_some() {
                system_unprovable = Some(ProofReason::new(reason::LOADER_MODIFIED));
            } else {
                system_failures.push(ProofFailure {
                    code: reason::LOADER_UNRECOGNIZED.to_string(),
                    detail: "anchor marker present without nod/loader.nix".to_string(),
                    system: Some(name.clone()),
                    path: None,
                });
            }
        }
        let detected_version = match surface.loader_file_detection(candidate_source) {
            nod_domain::config_layer::LoaderFileDetection::Canonical { version, .. } => {
                Some(version)
            }
            _ => None,
        };
        let version_supported = matches!(loader.version.as_deref(), Some("1") | Some("2"));
        let version_matches = detected_version
            .as_deref()
            .is_none_or(|version| loader.version.as_deref() == Some(version));
        if !version_supported || !version_matches {
            system_failures.push(ProofFailure {
                code: reason::LOADER_UNRECOGNIZED.to_string(),
                detail: format!(
                    "unsupported loader version {:?} (detected file version {:?})",
                    loader.version, detected_version
                ),
                system: Some(name.clone()),
                path: None,
            });
        }
        if loader.system.as_deref() != Some(name.as_str()) {
            system_failures.push(ProofFailure {
                code: reason::ANCHOR_SYSTEM_MISMATCH.to_string(),
                detail: format!(
                    "anchor loader system {:?} does not match discovered system `{name}`",
                    loader.system
                ),
                system: Some(name.clone()),
                path: None,
            });
        }
        let mut actual = loader.applied.clone();
        actual.sort();
        let expected = expected_markers(intent_set, name);
        if actual != expected {
            system_failures.push(ProofFailure {
                code: reason::MARKER_MISMATCH.to_string(),
                detail: format!("marker ids {actual:?} do not match expected {expected:?}"),
                system: Some(name.clone()),
                path: None,
            });
        }
        match bounded_query(
            surface.query_base_view(candidate_source, system, &SurfaceQuery::Marker, env, false),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::Marker(marker)) => {
                if !marker.present {
                    system_failures.push(ProofFailure {
                        code: reason::MARKER_MISMATCH.to_string(),
                        detail: "base-view anchor marker option is absent".to_string(),
                        system: Some(name.clone()),
                        path: None,
                    });
                } else if !marker.ids.is_empty() {
                    system_failures.push(ProofFailure {
                        code: reason::MARKER_MISMATCH.to_string(),
                        detail: format!("base-view marker ids must be empty, got {:?}", marker.ids),
                        system: Some(name.clone()),
                        path: None,
                    });
                }
            }
            Ok(_) => system_failures.push(ProofFailure {
                code: reason::MARKER_INVALID.to_string(),
                detail: "adapter returned a non-marker base-view observation".to_string(),
                system: Some(name.clone()),
                path: None,
            }),
            Err(error) => {
                if matches!(
                    &error,
                    NodError::ConfigLayer { code, .. } if code == "config.invalid_result"
                ) {
                    system_failures.push(ProofFailure {
                        code: reason::MARKER_INVALID.to_string(),
                        detail: "base-view anchor marker is malformed".to_string(),
                        system: Some(name.clone()),
                        path: None,
                    });
                } else if system_unprovable.is_none() {
                    system_unprovable = Some(if !capabilities.base_view {
                        ProofReason::new(reason::HAND_UNDER_OVERRIDE_UNVERIFIED)
                    } else {
                        reason_from_error(&error, reason::CANDIDATE_EVALUATION_FAILED)
                    });
                }
            }
        }
        if !system_failures.is_empty() {
            global_failures.extend(system_failures.clone());
            by_system.insert(
                name.clone(),
                ProofResult::Failed {
                    failures: system_failures,
                },
            );
        } else if let Some(reason_obj) = system_unprovable {
            if !unprovable_reasons.contains(&reason_obj) {
                unprovable_reasons.push(reason_obj.clone());
            }
            by_system.insert(name.clone(), ProofResult::Unprovable { reason: reason_obj });
        } else {
            by_system.insert(name.clone(), ProofResult::Proven);
        }
    }
    if absent_count > 0 && present_count > 0 {
        global_failures.push(ProofFailure {
            code: reason::MARKER_MISMATCH.to_string(),
            detail: "anchor loader is present on some systems and absent on others".to_string(),
            system: None,
            path: None,
        });
    }
    let global = if !global_failures.is_empty() {
        ProofResult::Failed {
            failures: global_failures,
        }
    } else if !unprovable_reasons.is_empty() {
        ProofResult::Unprovable {
            reason: unprovable_reasons[0].clone(),
        }
    } else if present_count > 0 {
        ProofResult::Proven
    } else {
        ProofResult::not_evaluated(reason::NO_ANCHOR)
    };
    Ok((global, by_system))
}

fn evaluate_isolation_full(
    request: &CheckRequest,
    outcomes: &[SystemOutcome],
    scope: &BTreeSet<String>,
) -> ProofResult {
    let out_of_scope: Vec<&SystemOutcome> = outcomes
        .iter()
        .filter(|outcome| !scope.contains(&outcome.system.name))
        .collect();
    if out_of_scope.is_empty() {
        return ProofResult::not_evaluated(reason::NO_OUT_OF_SCOPE_SYSTEMS);
    }
    let mut target_paths: Vec<ConfigPath> = if !request.paths.is_empty() {
        request
            .paths
            .iter()
            .cloned()
            .map(ConfigPath::option)
            .collect()
    } else {
        outcomes
            .iter()
            .filter(|outcome| scope.contains(&outcome.system.name))
            .flat_map(|outcome| {
                outcome
                    .paths
                    .iter()
                    .filter(|path| path.change.change != ChangeKind::Unchanged)
                    .map(|path| path.change.path.clone())
            })
            .collect()
    };
    target_paths.sort_by(|left, right| left.option.cmp(&right.option));
    target_paths.dedup_by(|left, right| same_path(left, right));
    if target_paths.is_empty() {
        return ProofResult::Proven;
    }
    let mut failures = Vec::new();
    let mut unprovable: Option<ProofReason> = None;
    for outcome in out_of_scope {
        if outcome.status == CheckStatus::NotEvaluated || !outcome.candidate_present {
            let reason_obj = outcome
                .candidate_failed_reason
                .clone()
                .or_else(|| outcome.base_failed_reason.clone())
                .unwrap_or_else(|| ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED));
            if unprovable.is_none() {
                unprovable = Some(reason_obj);
            }
            continue;
        }
        for path in &target_paths {
            let found = outcome
                .paths
                .iter()
                .find(|evaluated| same_path(&evaluated.change.path, path));
            if let Some(evaluated) = found {
                if evaluated.change.change.is_change() {
                    failures.push(ProofFailure {
                        code: "changed_out_of_scope".to_string(),
                        detail: format!(
                            "path `{}` changed on out-of-scope system '{}'",
                            path.display_dotted(),
                            outcome.system.name
                        ),
                        system: Some(outcome.system.name.clone()),
                        path: Some(path.clone()),
                    });
                } else if evaluated.change.change == ChangeKind::Unknown && unprovable.is_none() {
                    unprovable = Some(
                        evaluated
                            .candidate_failed_reason
                            .clone()
                            .or_else(|| evaluated.base_failed_reason.clone())
                            .unwrap_or_else(|| {
                                ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED)
                            }),
                    );
                }
            }
        }
    }
    if !failures.is_empty() {
        ProofResult::Failed { failures }
    } else if let Some(reason_obj) = unprovable {
        ProofResult::Unprovable { reason: reason_obj }
    } else {
        ProofResult::Proven
    }
}

async fn closure_drv_path(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    env: &EvalEnvironment,
    base_view: bool,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<Option<String>, ProofReason> {
    let query = SurfaceQuery::SystemClosure {
        include_assertions: false,
    };
    let future = if base_view {
        surface.query_base_view(source, system, &query, env, false)
    } else {
        surface.query(source, system, &query, env, false)
    };
    match bounded_query(future, deadline, timeout_secs).await {
        Ok(Observation::Closure(observation)) => {
            if observation.evaluation_failed {
                return Err(ProofReason::new(reason::CLOSURE_EVALUATION_FAILED));
            }
            Ok(observation.drv_path.filter(|path| !path.is_empty()))
        }
        Ok(_) => Err(ProofReason::new(reason::CLOSURE_EVALUATION_FAILED)),
        Err(error) => {
            let reason_obj = reason_from_error(&error, reason::CLOSURE_EVALUATION_FAILED);
            if reason_obj.code == reason::TIMEOUT {
                Err(reason_obj)
            } else {
                Err(ProofReason::new(reason::CLOSURE_EVALUATION_FAILED))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_closure_isolation(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    base_source: &SourceState,
    candidate_source: &SourceState,
    candidate_systems: &BTreeMap<String, SystemRef>,
    env: &EvalEnvironment,
    scope: &BTreeSet<String>,
    deadline: Instant,
    propose_context: bool,
) -> Result<
    (
        ProofResult,
        BTreeMap<String, ClosureAttribution>,
        BTreeMap<String, SystemDerivationDiff>,
    ),
    ApiError,
> {
    let out_of_scope: Vec<(String, SystemRef)> = candidate_systems
        .iter()
        .filter(|(name, _)| !scope.contains(*name))
        .map(|(name, system)| (name.clone(), system.clone()))
        .collect();
    if out_of_scope.is_empty() {
        return Ok((
            ProofResult::not_evaluated(reason::NO_OUT_OF_SCOPE_SYSTEMS),
            BTreeMap::new(),
            BTreeMap::new(),
        ));
    }
    let timeout = service.limits.closure_timeout_secs;
    let mut attributions: BTreeMap<String, ClosureAttribution> = BTreeMap::new();
    let mut diffs: BTreeMap<String, SystemDerivationDiff> = BTreeMap::new();
    let mut failures: Vec<ProofFailure> = Vec::new();
    let mut unprovables: Vec<ProofReason> = Vec::new();
    for (name, system) in out_of_scope {
        let marker_empty = match bounded_query(
            surface.query(candidate_source, &system, &SurfaceQuery::Marker, env, false),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::Marker(marker)) => marker.ids.is_empty(),
            _ => false,
        };
        let base =
            closure_drv_path(surface, base_source, &system, env, false, deadline, timeout).await;
        let candidate = closure_drv_path(
            surface,
            candidate_source,
            &system,
            env,
            false,
            deadline,
            timeout,
        )
        .await;
        let control = if surface.capabilities().base_view {
            closure_drv_path(
                surface,
                candidate_source,
                &system,
                env,
                true,
                deadline,
                timeout,
            )
            .await
        } else {
            Err(ProofReason::new(reason::CLOSURE_EVALUATION_FAILED))
        };
        let mut attribution = match (&base, &candidate, &control) {
            (Ok(base), Ok(candidate), Ok(control)) => attribute_closure(
                base.as_deref(),
                candidate.as_deref(),
                control.as_deref(),
                marker_empty,
            ),
            (Err(reason_obj), _, _) | (_, Err(reason_obj), _) | (_, _, Err(reason_obj)) => {
                ClosureAttribution::Unevaluated(reason_obj.clone())
            }
        };
        // `check --full` computes derivation diffs only for out-of-scope
        // systems whose drvPath changed (E10). The diff refines SourceCoupling
        // into proved source coupling, hand change or unintended effect.
        if let (Ok(base_drv), Ok(candidate_drv)) = (&base, &candidate) {
            if base_drv.is_some() && base_drv != candidate_drv {
                let diff = derivation_diff_for(
                    service,
                    base_drv.as_deref(),
                    candidate_drv.as_deref(),
                    Some(base_source),
                    Some(candidate_source),
                    deadline,
                    timeout,
                )
                .await;
                if matches!(attribution, ClosureAttribution::SourceCoupling) {
                    match &diff {
                        SystemDerivationDiff::Equal | SystemDerivationDiff::SourceCouplingOnly => {
                            // SourceCoupling counts as a proven I3 pass only
                            // when SourceCouplingOnly is proved.
                        }
                        SystemDerivationDiff::Changed {
                            root_causes,
                            dependency_paths,
                            truncated,
                        } => {
                            let detail = format!(
                                "out-of-scope system `{name}` closure changed with content root causes ({} root causes, {} dependency paths, truncated={truncated})",
                                root_causes.len(),
                                dependency_paths.len()
                            );
                            if propose_context {
                                attribution = ClosureAttribution::UnintendedEffect;
                                failures.push(ProofFailure {
                                    code: reason::UNINTENDED_EFFECT.to_string(),
                                    detail,
                                    system: Some(name.clone()),
                                    path: None,
                                });
                            } else {
                                attribution = ClosureAttribution::HandChange;
                            }
                        }
                        SystemDerivationDiff::Unprovable { reason: reason_obj } => {
                            attribution = ClosureAttribution::Unevaluated(reason_obj.clone());
                            if !unprovables.contains(reason_obj) {
                                unprovables.push(reason_obj.clone());
                            }
                        }
                    }
                }
                diffs.insert(name.clone(), diff);
            }
        }
        match &attribution {
            ClosureAttribution::Unchanged
            | ClosureAttribution::HandChange
            | ClosureAttribution::SourceCoupling => {}
            ClosureAttribution::CrossSystemReference => {
                let path_detail = diffs
                    .get(&name)
                    .map(|diff| diff.detail_redacted())
                    .unwrap_or_else(|| "dependency path unavailable".to_string());
                failures.push(ProofFailure {
                    code: reason::CROSS_SYSTEM_REFERENCE.to_string(),
                    detail: format!(
                        "out-of-scope system `{name}` closure changed via cross-system reference ({path_detail})"
                    ),
                    system: Some(name.clone()),
                    path: None,
                });
            }
            ClosureAttribution::UnintendedEffect => failures.push(ProofFailure {
                code: reason::UNINTENDED_EFFECT.to_string(),
                detail: format!("out-of-scope system `{name}` has an unintended intent effect"),
                system: Some(name.clone()),
                path: None,
            }),
            ClosureAttribution::Unevaluated(reason_obj) => {
                if !unprovables.contains(reason_obj) {
                    unprovables.push(reason_obj.clone());
                }
            }
        }
        attributions.insert(name, attribution);
    }
    let global = if !failures.is_empty() {
        ProofResult::Failed { failures }
    } else if !unprovables.is_empty() {
        ProofResult::Unprovable {
            reason: unprovables[0].clone(),
        }
    } else {
        ProofResult::Proven
    };
    Ok((global, attributions, diffs))
}

async fn evaluate_level4(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    candidate_source: &SourceState,
    candidate_systems: &BTreeMap<String, SystemRef>,
    env: &EvalEnvironment,
    deadline: Instant,
) -> Result<
    (
        ProofResult,
        BTreeMap<String, FullSystemReport>,
        BTreeMap<String, ProofResult>,
    ),
    ApiError,
> {
    let timeout = service.limits.closure_timeout_secs;
    let mut reports: BTreeMap<String, FullSystemReport> = BTreeMap::new();
    let mut proofs: BTreeMap<String, ProofResult> = BTreeMap::new();
    let mut failures: Vec<ProofFailure> = Vec::new();
    let mut unprovables: Vec<ProofReason> = Vec::new();
    let mut all_proven = !candidate_systems.is_empty();
    for (name, system) in candidate_systems {
        let query = SurfaceQuery::SystemClosure {
            include_assertions: true,
        };
        match bounded_query(
            surface.query(candidate_source, system, &query, env, false),
            deadline,
            timeout,
        )
        .await
        {
            Ok(Observation::Closure(observation)) => {
                reports.insert(
                    name.clone(),
                    FullSystemReport {
                        drv_path: observation.drv_path.clone(),
                        failed_assertions: observation.failed_assertions.clone(),
                        warnings: observation.warnings.clone(),
                    },
                );
                let proof = if !observation.failed_assertions.is_empty() {
                    let system_failures: Vec<ProofFailure> = observation
                        .failed_assertions
                        .iter()
                        .map(|message| ProofFailure {
                            code: reason::ASSERTION_FAILED.to_string(),
                            detail: message.clone(),
                            system: Some(name.clone()),
                            path: None,
                        })
                        .collect();
                    failures.extend(system_failures.clone());
                    all_proven = false;
                    ProofResult::Failed {
                        failures: system_failures,
                    }
                } else if !observation.evaluation_failed && observation.drv_path.is_some() {
                    ProofResult::Proven
                } else {
                    let reason_obj = ProofReason::new(reason::CLOSURE_EVALUATION_FAILED);
                    unprovables.push(reason_obj.clone());
                    all_proven = false;
                    ProofResult::Unprovable { reason: reason_obj }
                };
                proofs.insert(name.clone(), proof);
            }
            Ok(_) => {
                let reason_obj = ProofReason::new(reason::CLOSURE_EVALUATION_FAILED);
                reports.insert(
                    name.clone(),
                    FullSystemReport {
                        drv_path: None,
                        failed_assertions: Vec::new(),
                        warnings: Vec::new(),
                    },
                );
                if !unprovables.contains(&reason_obj) {
                    unprovables.push(reason_obj.clone());
                }
                all_proven = false;
                proofs.insert(name.clone(), ProofResult::Unprovable { reason: reason_obj });
            }
            Err(error) => {
                let reason_obj = reason_from_error(&error, reason::CLOSURE_EVALUATION_FAILED);
                reports.insert(
                    name.clone(),
                    FullSystemReport {
                        drv_path: None,
                        failed_assertions: Vec::new(),
                        warnings: Vec::new(),
                    },
                );
                if !unprovables.contains(&reason_obj) {
                    unprovables.push(reason_obj.clone());
                }
                all_proven = false;
                proofs.insert(name.clone(), ProofResult::Unprovable { reason: reason_obj });
            }
        }
    }
    let global = if !failures.is_empty() {
        ProofResult::Failed { failures }
    } else if !unprovables.is_empty() {
        ProofResult::Unprovable {
            reason: unprovables[0].clone(),
        }
    } else if all_proven {
        ProofResult::Proven
    } else {
        ProofResult::not_evaluated(reason::LEVEL4_DEFERRED)
    };
    Ok((global, reports, proofs))
}

#[allow(clippy::too_many_arguments)]
fn lock_unusable_report(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    candidate_state: &SourceState,
    base_commit: &str,
    repo: &Path,
    capabilities: SurfaceCapabilities,
    surface_id: &str,
) -> CheckReport {
    let coverage = build_coverage(
        surface_id,
        surface.discovered_via(),
        capabilities,
        Vec::new(),
        surface.coverage_limitations(),
    );
    let base = SourceSummary {
        revision: base_commit.to_string(),
        source_path: repo.display().to_string(),
        digest: None,
        pinned: false,
        dirty: false,
        tree: None,
        untracked: UntrackedSummary {
            count: 0,
            included: false,
        },
    };
    let proof = ProofLevels::new(
        ProofResult::Failed {
            failures: vec![ProofFailure {
                code: "lock_unusable".to_string(),
                detail: "read-only lock preflight failed".to_string(),
                system: None,
                path: None,
            }],
        },
        ProofResult::not_evaluated(reason::NO_ANCHOR),
        ProofResult::unprovable("lock_unusable"),
        ProofResult::not_evaluated(reason::NO_EXPLICIT_SCOPE),
    );
    CheckReport {
        schema_version: CONFIG_LAYER_SCHEMA_VERSION,
        status: CheckStatus::Failed,
        base,
        candidate: candidate_state.summary(),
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
        coverage,
        proof,
        systems: Vec::new(),
        drift: Vec::new(),
        brings: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_structural(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    candidate_source: &SourceState,
    candidate_systems: &BTreeMap<String, SystemRef>,
    env: &EvalEnvironment,
    capabilities: SurfaceCapabilities,
    deadline: Instant,
) -> Result<(ProofResult, BTreeMap<String, ProofResult>), ApiError> {
    let mut by_system: BTreeMap<String, ProofResult> = BTreeMap::new();
    if !capabilities.structural_marker {
        for name in candidate_systems.keys() {
            by_system.insert(name.clone(), ProofResult::not_evaluated(reason::NO_ANCHOR));
        }
        return Ok((ProofResult::not_evaluated(reason::NO_ANCHOR), by_system));
    }
    // A2: read expected ids from the evaluated candidate snapshot, not the
    // checkout, so untracked intent files cannot cause a false mismatch.
    let scan = match service
        .source_fetch
        .scan_intents(&candidate_source.snapshot.source_path)
        .await
    {
        Ok(Some(scan)) => Some(scan),
        Ok(None) | Err(_) => None,
    };
    let mut present_count = 0usize;
    let mut absent_count = 0usize;
    let mut failures: Vec<ProofFailure> = Vec::new();
    let mut deferred_or_error: Option<ProofReason> = None;
    let mut observations: BTreeMap<String, (bool, Vec<String>)> = BTreeMap::new();
    for (name, system) in candidate_systems {
        match bounded_query(
            surface.query(candidate_source, system, &SurfaceQuery::Marker, env, false),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await
        {
            Ok(Observation::Marker(marker)) => {
                if marker.present {
                    present_count += 1;
                } else {
                    absent_count += 1;
                }
                observations.insert(name.clone(), (marker.present, marker.ids));
            }
            Ok(_) => {
                return Err(ApiError::from(NodError::config_layer(
                    "config.invalid_result",
                    "adapter returned a non-marker observation for a marker query",
                )))
            }
            Err(error) => {
                if matches!(&error, NodError::ConfigLayer { code, .. } if code == "config.invalid_result")
                {
                    let failure = ProofFailure {
                        code: reason::MARKER_INVALID.to_string(),
                        detail: "anchor marker option is not a list of strings".to_string(),
                        system: Some(name.clone()),
                        path: None,
                    };
                    failures.push(failure.clone());
                    by_system.insert(
                        name.clone(),
                        ProofResult::Failed {
                            failures: vec![failure],
                        },
                    );
                } else {
                    let reason_obj = reason_from_error(&error, reason::CANDIDATE_EVALUATION_FAILED);
                    deferred_or_error = Some(reason_obj.clone());
                    by_system.insert(
                        name.clone(),
                        ProofResult::NotEvaluated { reason: reason_obj },
                    );
                }
            }
        }
    }
    if !failures.is_empty() {
        let global = ProofResult::Failed {
            failures: failures.clone(),
        };
        for name in candidate_systems.keys() {
            by_system
                .entry(name.clone())
                .or_insert_with(|| global.clone());
        }
        return Ok((global, by_system));
    }
    if present_count == 0 && absent_count > 0 {
        for name in candidate_systems.keys() {
            by_system.insert(name.clone(), ProofResult::not_evaluated(reason::NO_ANCHOR));
        }
        return Ok((ProofResult::not_evaluated(reason::NO_ANCHOR), by_system));
    }
    if absent_count > 0 && present_count > 0 {
        failures.push(ProofFailure {
            code: reason::MARKER_MISMATCH.to_string(),
            detail: "anchor marker is present on some systems and absent on others".to_string(),
            system: None,
            path: None,
        });
        let global = ProofResult::Failed {
            failures: failures.clone(),
        };
        for name in candidate_systems.keys() {
            by_system
                .entry(name.clone())
                .or_insert_with(|| global.clone());
        }
        return Ok((global, by_system));
    }
    let Some(scan) = scan else {
        if let Some(reason_obj) = deferred_or_error {
            for name in candidate_systems.keys() {
                by_system
                    .entry(name.clone())
                    .or_insert_with(|| ProofResult::NotEvaluated {
                        reason: reason_obj.clone(),
                    });
            }
            return Ok((ProofResult::NotEvaluated { reason: reason_obj }, by_system));
        }
        for name in candidate_systems.keys() {
            by_system.insert(
                name.clone(),
                ProofResult::not_evaluated(reason::INTENT_SCHEMA_DEFERRED),
            );
        }
        return Ok((
            ProofResult::not_evaluated(reason::INTENT_SCHEMA_DEFERRED),
            by_system,
        ));
    };
    if let Some(reason_obj) = deferred_or_error {
        for name in candidate_systems.keys() {
            by_system
                .entry(name.clone())
                .or_insert_with(|| ProofResult::NotEvaluated {
                    reason: reason_obj.clone(),
                });
        }
        return Ok((ProofResult::NotEvaluated { reason: reason_obj }, by_system));
    }
    for (name, (present, ids)) in observations {
        let mut actual = ids.clone();
        actual.sort();
        let expected = scan.expected_ids(&name);
        if !present || actual != expected {
            let failure = ProofFailure {
                code: reason::MARKER_MISMATCH.to_string(),
                detail: if present {
                    format!(
                        "marker ids {:?} do not match expected {:?}",
                        actual, expected
                    )
                } else {
                    "anchor marker option is absent".to_string()
                },
                system: Some(name.clone()),
                path: None,
            };
            failures.push(failure.clone());
            by_system.insert(
                name.clone(),
                ProofResult::Failed {
                    failures: vec![ProofFailure {
                        code: reason::MARKER_MISMATCH.to_string(),
                        detail: "marker ids do not match the minimal intent scan".to_string(),
                        system: Some(name.clone()),
                        path: None,
                    }],
                },
            );
        } else {
            by_system.insert(name.clone(), ProofResult::Proven);
        }
    }
    let global = if !failures.is_empty() {
        ProofResult::Failed { failures }
    } else if !candidate_systems.is_empty() {
        ProofResult::Proven
    } else {
        ProofResult::not_evaluated(reason::NO_ANCHOR)
    };
    Ok((global, by_system))
}

fn evaluate_isolation(request: &CheckRequest, outcomes: &[SystemOutcome]) -> ProofResult {
    let Some(target_name) = &request.system else {
        return ProofResult::not_evaluated(reason::NO_EXPLICIT_SCOPE);
    };
    let Some(target) = outcomes
        .iter()
        .find(|outcome| &outcome.system.name == target_name)
    else {
        return ProofResult::not_evaluated(reason::NO_EXPLICIT_SCOPE);
    };
    let mut target_paths: Vec<ConfigPath> = if !request.paths.is_empty() {
        request
            .paths
            .iter()
            .cloned()
            .map(ConfigPath::option)
            .collect()
    } else {
        target
            .paths
            .iter()
            .filter(|path| path.change.change != ChangeKind::Unchanged)
            .map(|path| path.change.path.clone())
            .collect()
    };
    target_paths.sort_by(|left, right| left.option.cmp(&right.option));
    target_paths.dedup_by(|left, right| same_path(left, right));
    if target_paths.is_empty() {
        return ProofResult::Proven;
    }
    let mut failures = Vec::new();
    let mut unprovable: Option<ProofReason> = None;
    for outcome in outcomes {
        if &outcome.system.name == target_name {
            continue;
        }
        if outcome.status == CheckStatus::NotEvaluated || !outcome.candidate_present {
            let reason_obj = outcome
                .candidate_failed_reason
                .clone()
                .or_else(|| outcome.base_failed_reason.clone())
                .unwrap_or_else(|| ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED));
            if unprovable.is_none() {
                unprovable = Some(reason_obj);
            }
            continue;
        }
        for path in &target_paths {
            let found = outcome
                .paths
                .iter()
                .find(|evaluated| same_path(&evaluated.change.path, path));
            if let Some(evaluated) = found {
                if evaluated.change.change.is_change() {
                    failures.push(ProofFailure {
                        code: "changed_out_of_scope".to_string(),
                        detail: format!(
                            "path `{}` changed on out-of-scope system '{}'",
                            path.display_dotted(),
                            outcome.system.name
                        ),
                        system: Some(outcome.system.name.clone()),
                        path: Some(path.clone()),
                    });
                } else if evaluated.change.change == ChangeKind::Unknown && unprovable.is_none() {
                    unprovable = Some(
                        evaluated
                            .candidate_failed_reason
                            .clone()
                            .or_else(|| evaluated.base_failed_reason.clone())
                            .unwrap_or_else(|| {
                                ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED)
                            }),
                    );
                }
            }
        }
    }
    if !failures.is_empty() {
        ProofResult::Failed { failures }
    } else if let Some(reason_obj) = unprovable {
        ProofResult::Unprovable { reason: reason_obj }
    } else {
        ProofResult::Proven
    }
}

#[allow(clippy::too_many_arguments)]
async fn query_module_entry(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    module: &ModuleRef,
    env: &EvalEnvironment,
    deadline: Instant,
    base_view: bool,
) -> Result<ModuleGraphEntry, ProofFailure> {
    let query = SurfaceQuery::ModuleGraph {
        modules: vec![module.clone()],
    };
    let future = if base_view {
        surface.query_base_view(source, system, &query, env, false)
    } else {
        surface.query(source, system, &query, env, false)
    };
    match bounded_query(future, deadline, service.limits.query_timeout_secs).await {
        Ok(Observation::ModuleGraph(observation)) => observation
            .entries
            .into_iter()
            .find(|entry| entry.module == *module)
            .ok_or_else(|| ProofFailure {
                code: reason::MODULE_GRAPH_UNAVAILABLE.to_string(),
                detail: "module graph observation did not contain the requested module".to_string(),
                system: Some(system.name.clone()),
                path: None,
            }),
        Ok(_) => Err(ProofFailure {
            code: reason::MODULE_GRAPH_UNAVAILABLE.to_string(),
            detail: "adapter returned a non-module-graph observation".to_string(),
            system: Some(system.name.clone()),
            path: None,
        }),
        Err(_) => Err(ProofFailure {
            code: reason::MODULE_GRAPH_UNAVAILABLE.to_string(),
            detail: "module graph is unavailable on the evaluated system".to_string(),
            system: Some(system.name.clone()),
            path: None,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn query_package_value(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    path: &OptionPath,
    env: &EvalEnvironment,
    deadline: Instant,
    base_view: bool,
) -> Result<PackageValueObservation, ProofFailure> {
    let query = SurfaceQuery::PackageValue { path: path.clone() };
    let future = if base_view {
        surface.query_base_view(source, system, &query, env, false)
    } else {
        surface.query(source, system, &query, env, false)
    };
    match bounded_query(future, deadline, service.limits.query_timeout_secs).await {
        Ok(Observation::PackageValue(observation)) => Ok(observation),
        Ok(_) => Err(ProofFailure {
            code: reason::PACKAGE_MISMATCH.to_string(),
            detail: "adapter returned a non-package observation".to_string(),
            system: Some(system.name.clone()),
            path: Some(ConfigPath::option(path.clone())),
        }),
        Err(_) => Err(ProofFailure {
            code: reason::PACKAGE_MISMATCH.to_string(),
            detail: "package value query failed".to_string(),
            system: Some(system.name.clone()),
            path: Some(ConfigPath::option(path.clone())),
        }),
    }
}

async fn evaluate_intent_level2(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    candidate_source: &SourceState,
    systems: &BTreeMap<String, SystemRef>,
    env: &EvalEnvironment,
    deadline: Instant,
    intent_set: &IntentSet,
) -> Result<BTreeMap<String, Vec<ProofFailure>>, ApiError> {
    let mut failures_by_system: BTreeMap<String, Vec<ProofFailure>> = BTreeMap::new();
    for (name, system) in systems {
        let mut failures = Vec::new();
        for document in intent_set.documents.values() {
            if !document.scope.systems.iter().any(|scope| scope == name) {
                continue;
            }
            if document.op == IntentOp::ExcludeModule {
                let Some(module) = &document.module else {
                    continue;
                };
                let q = query_module_entry(
                    service,
                    surface,
                    candidate_source,
                    system,
                    module,
                    env,
                    deadline,
                    false,
                )
                .await;
                let v = query_module_entry(
                    service,
                    surface,
                    candidate_source,
                    system,
                    module,
                    env,
                    deadline,
                    true,
                )
                .await;
                match (q, v) {
                    (Ok(q), Ok(v)) => {
                        if !q.present || !q.disabled || !v.present || v.disabled {
                            failures.push(ProofFailure {
                                code: reason::EXCLUSION_INEFFECTIVE.to_string(),
                                detail: format!(
                                    "module `{}:{}` candidate disabled={} base-view disabled={}",
                                    module.kind.as_str(),
                                    module.path,
                                    q.disabled,
                                    v.disabled
                                ),
                                system: Some(name.clone()),
                                path: None,
                            });
                        }
                    }
                    (Err(failure), _) | (_, Err(failure)) => failures.push(failure),
                }
                continue;
            }
            if let Some(IntentValue::Package(package)) = &document.value {
                let Some(path) = &document.path else {
                    continue;
                };
                let q = query_package_value(
                    service,
                    surface,
                    candidate_source,
                    system,
                    path,
                    env,
                    deadline,
                    false,
                )
                .await;
                let v = query_package_value(
                    service,
                    surface,
                    candidate_source,
                    system,
                    path,
                    env,
                    deadline,
                    true,
                )
                .await;
                let (q, v) = match (q, v) {
                    (Ok(q), Ok(v)) => (q, v),
                    (Err(failure), _) | (_, Err(failure)) => {
                        failures.push(failure);
                        continue;
                    }
                };
                if let Some(expected_error) = &q.expected_error {
                    failures.push(ProofFailure {
                        code: if expected_error == "not_derivation" {
                            reason::PACKAGE_NOT_DERIVATION.to_string()
                        } else {
                            reason::PACKAGE_MISMATCH.to_string()
                        },
                        detail: format!(
                            "expected package `{}` could not be resolved: {expected_error}",
                            package
                                .attrs()
                                .iter()
                                .map(|attr| attr.join("."))
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                        system: Some(name.clone()),
                        path: Some(ConfigPath::option(path.clone())),
                    });
                    continue;
                }
                let mismatch = if q.expected_is_list {
                    if !q.is_list {
                        true
                    } else {
                        let expected_missing = q.expected_drv_paths.iter().any(|expected| {
                            let needed = q
                                .expected_drv_paths
                                .iter()
                                .filter(|candidate| *candidate == expected)
                                .count();
                            let present = q
                                .drv_paths
                                .iter()
                                .filter(|candidate| *candidate == expected)
                                .count();
                            present < needed
                        });
                        let base =
                            Value::Array(v.drv_paths.iter().cloned().map(Value::String).collect());
                        let candidate =
                            Value::Array(q.drv_paths.iter().cloned().map(Value::String).collect());
                        expected_missing
                            || !verify_add_preserved(Some(&base), &candidate, Collection::List)
                    }
                } else {
                    q.drv_paths.len() != 1
                        || q.expected_drv_paths.len() != 1
                        || q.drv_paths != q.expected_drv_paths
                };
                if mismatch {
                    failures.push(ProofFailure {
                        code: reason::PACKAGE_MISMATCH.to_string(),
                        detail: format!(
                            "package value at `{}` does not match expected drvPath(s) on `{name}`",
                            path.display_dotted()
                        ),
                        system: Some(name.clone()),
                        path: Some(ConfigPath::option(path.clone())),
                    });
                }
            }
        }
        if !failures.is_empty() {
            failures_by_system.insert(name.clone(), failures);
        }
    }
    Ok(failures_by_system)
}

fn resolve_selector_for_drift(
    selector: &Selector,
    inventory: &[HostEntity],
    systems: &BTreeMap<String, SystemRef>,
) -> Vec<String> {
    let selected = TargetSelection::select(
        inventory.to_vec(),
        None,
        selector.tag.as_deref(),
        selector.role.as_deref(),
        selector.all,
        "",
    );
    let mut names: Vec<String> = selected
        .into_iter()
        .map(|host| host.name)
        .filter(|name| systems.contains_key(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compute_full_drift(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    candidate_source: &SourceState,
    systems: &BTreeMap<String, SystemRef>,
    env: &EvalEnvironment,
    deadline: Instant,
    intent_set: &IntentSet,
    inventory: Option<&[HostEntity]>,
) -> Result<Vec<DriftFinding>, ApiError> {
    let mut resolved: BTreeMap<IntentId, Vec<String>> = BTreeMap::new();
    if let Some(inventory) = inventory {
        for document in intent_set.documents.values() {
            if let Some(selector) = &document.scope.selector {
                resolved.insert(
                    document.id.clone(),
                    resolve_selector_for_drift(selector, inventory, systems),
                );
            }
        }
    }
    let mut bases: BTreeMap<(IntentId, String), Value> = BTreeMap::new();
    for document in intent_set.documents.values() {
        if document.freeze.is_none() {
            continue;
        }
        let Some(path) = &document.path else {
            continue;
        };
        for (name, system) in systems {
            if !document.scope.systems.iter().any(|scope| scope == name) {
                continue;
            }
            let query = SurfaceQuery::Option {
                path: path.clone(),
                include_descriptor: false,
                include_definitions: false,
            };
            let Ok(Observation::Option { observation, .. }) = bounded_query(
                surface.query_base_view(candidate_source, system, &query, env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await
            else {
                continue;
            };
            if let Some(value) = observation.value.json_value() {
                bases.insert((document.id.clone(), name.clone()), value.clone());
            }
        }
    }
    Ok(drift_findings(intent_set, &resolved, &bases))
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_exclusion_isolation(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    base_source: &SourceState,
    candidate_source: &SourceState,
    systems: &BTreeMap<String, SystemRef>,
    scope: &BTreeSet<String>,
    env: &EvalEnvironment,
    deadline: Instant,
    intent_set: &IntentSet,
) -> Result<Vec<ProofFailure>, ApiError> {
    let out_of_scope: Vec<&SystemRef> = systems
        .iter()
        .filter(|(name, _)| !scope.contains(*name))
        .map(|(_, system)| system)
        .collect();
    if out_of_scope.is_empty() {
        return Ok(Vec::new());
    }
    let mut failures = Vec::new();
    for document in intent_set.documents.values() {
        if document.op != IntentOp::ExcludeModule {
            continue;
        }
        let Some(module) = &document.module else {
            continue;
        };
        for system in &out_of_scope {
            if document
                .scope
                .systems
                .iter()
                .any(|name| name == &system.name)
            {
                continue;
            }
            let query = SurfaceQuery::ModuleGraph {
                modules: vec![module.clone()],
            };
            let before = bounded_query(
                surface.query(base_source, system, &query, env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await;
            let after = bounded_query(
                surface.query(candidate_source, system, &query, env, false),
                deadline,
                service.limits.query_timeout_secs,
            )
            .await;
            let entry_of = |result: Result<Observation, NodError>| match result {
                Ok(Observation::ModuleGraph(graph)) => graph
                    .entries
                    .into_iter()
                    .find(|entry| entry.module == *module)
                    .map(|entry| (entry.present, entry.disabled)),
                _ => None,
            };
            match (entry_of(before), entry_of(after)) {
                (Some(before), Some(after)) if before == after => {}
                (Some(_), Some(_)) => failures.push(ProofFailure {
                    code: "changed_out_of_scope".to_string(),
                    detail: format!(
                        "module `{}:{}` status changed on out-of-scope system '{}'",
                        module.kind.as_str(),
                        module.path,
                        system.name
                    ),
                    system: Some(system.name.clone()),
                    path: None,
                }),
                _ => failures.push(ProofFailure {
                    code: reason::MODULE_GRAPH_UNAVAILABLE.to_string(),
                    detail: "module graph is unavailable on an out-of-scope system".to_string(),
                    system: Some(system.name.clone()),
                    path: None,
                }),
            }
        }
    }
    Ok(failures)
}
