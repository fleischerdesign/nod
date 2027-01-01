//! `config_check` use case: read-only paired base/candidate evaluation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, build_coverage, normalize_observation, reason_from_error, ConfigLayerService,
    RawAccumulator,
};
use crate::contract::ApiError;
use nod_domain::config_layer::{
    reason, BaseViewSummary, ChangeKind, CheckReport, CheckStatus, ConfigPath, DerivedState,
    EvalEnvironment, EvalLimits, Observation, ObservationSummary, OptionDescriptor, OptionPath,
    PathChange, ProofFailure, ProofLevels, ProofReason, ProofResult, RawDetail, SourceState,
    SourceSummary, SurfaceCapabilities, SurfaceQuery, SystemCheckReport, SystemRef,
    UntrackedSummary, CONFIG_LAYER_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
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

    let base_input = request
        .base
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "HEAD".to_string());
    let base_commit = service
        .source_fetch
        .resolve_revision(&request.repo, &base_input)
        .await?;
    let candidate_state = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let head = service
        .source_fetch
        .head_revision(&request.repo)
        .await
        .unwrap_or_default()
        .unwrap_or_default();

    if !head.is_empty() && base_commit == head && !candidate_state.dirty {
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

    let mut base_state = service
        .source_fetch
        .source_at_revision(&request.repo, &base_commit)
        .await?;
    base_state.snapshot.revision = base_commit.clone();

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

    let (structural_global, structural_by_system) = evaluate_structural(
        service,
        surface.as_ref(),
        &candidate_state,
        &candidate_by_name,
        &env,
        capabilities,
        deadline,
    )
    .await?;
    for outcome in &mut outcomes {
        outcome.structural = structural_by_system
            .get(&outcome.system.name)
            .cloned()
            .unwrap_or_else(|| ProofResult::not_evaluated(reason::NO_ANCHOR));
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
    let schema_syntax = if !base_failure_reasons.is_empty() {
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

    let isolation_target_path = evaluate_isolation(&request, &outcomes);
    let proof = ProofLevels::new(
        schema_syntax,
        structural_global,
        value_paired,
        isolation_target_path,
    );

    let base_view_used = outcomes.iter().any(|outcome| outcome.base_view_used);
    let mut system_reports: Vec<SystemCheckReport> = Vec::new();
    for mut outcome in outcomes {
        let system_proof = ProofLevels {
            schema_syntax: outcome.schema_syntax,
            structural: outcome.structural,
            value_paired: outcome.value_paired,
            isolation_target_path: proof.isolation_target_path.clone(),
            isolation_closure: ProofResult::not_evaluated(reason::DEFERRED_CLOSURE_PROOF),
            full_systems: ProofResult::not_evaluated(reason::LEVEL4_DEFERRED),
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
        let status = system_status_from_changes(&changes, &system_proof);
        system_reports.push(SystemCheckReport {
            system: outcome.system,
            status,
            proof: system_proof,
            changes,
            raw,
        });
    }
    system_reports.sort_by(|left, right| left.system.name.cmp(&right.system.name));

    let status = nod_domain::config_layer::overall_check_status(&proof, &system_reports);
    let coverage = build_coverage(
        &surface_id,
        surface.discovered_via(),
        capabilities,
        surface.unsupported_surfaces(),
        surface.coverage_limitations(),
    );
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
    })
}

fn system_status_from_changes(changes: &[PathChange], proof: &ProofLevels) -> CheckStatus {
    if changes.iter().any(|change| change.state.is_failure()) {
        return CheckStatus::Failed;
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
