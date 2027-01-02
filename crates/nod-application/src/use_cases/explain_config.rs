//! `config_explain` use case: exact option/value-path explanation with
//! reach across discovered systems and optional paired base evaluation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, build_coverage, normalize_observation, reason_from_error, ConfigLayerService,
    RawAccumulator,
};
use crate::contract::ApiError;
use crate::use_cases::config_brings::{preference_from_observations, TargetObservation};
use nod_domain::config_layer::{
    reason, CheckStatus, ConfigPath, DerivedState, EvalEnvironment, EvalLimits, ExplainReport,
    Observation, ObservationSummary, OptionDescriptor, OptionPath, ProofReason, RawDetail,
    ReachNotEvaluated, ReachReport, SourceState, SurfaceQuery, SystemExplainReport, SystemRef,
    ValuePath, ValueRepr, CONFIG_LAYER_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::SurfaceAdapterPort;

/// Request for `config_explain`.
pub struct ExplainRequest {
    /// Repository/flake root.
    pub repo: PathBuf,
    /// Option path segments.
    pub option: OptionPath,
    /// Requested surface id.
    pub surface: Option<String>,
    /// Optional system name filter (`--on`).
    pub system: Option<String>,
    /// Optional base revision for paired states.
    pub base: Option<String>,
    /// Include redacted raw detail.
    pub raw: bool,
}

struct CandidateObservation {
    descriptor: Option<OptionDescriptor>,
    observation: Option<ObservationSummary>,
    raw: Option<RawDetail>,
    failure: Option<ProofReason>,
    declared: bool,
}

#[allow(clippy::too_many_arguments)]
async fn query_candidate(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    path: &ConfigPath,
    env: &EvalEnvironment,
    raw: bool,
    deadline: Instant,
    limits: &EvalLimits,
) -> CandidateObservation {
    let query = match path.value_path() {
        Some(value_path) => SurfaceQuery::Value {
            path: value_path,
            include_definitions: true,
        },
        None => SurfaceQuery::Option {
            path: path.option.clone(),
            include_descriptor: true,
            include_definitions: true,
        },
    };
    match bounded_query(
        surface.query(source, system, &query, env, raw),
        deadline,
        limits.query_timeout_secs,
    )
    .await
    {
        Ok(Observation::Option {
            descriptor,
            mut observation,
            raw,
        }) => {
            normalize_observation(&mut observation);
            let declared = descriptor.is_some();
            CandidateObservation {
                descriptor,
                observation: Some(observation),
                raw,
                failure: None,
                declared,
            }
        }
        Ok(Observation::Value {
            mut observation,
            raw,
        }) => {
            normalize_observation(&mut observation);
            CandidateObservation {
                descriptor: None,
                observation: Some(observation),
                raw,
                failure: None,
                declared: true,
            }
        }
        Ok(_) => CandidateObservation {
            descriptor: None,
            observation: None,
            raw: None,
            failure: Some(ProofReason::with_detail(
                reason::CANDIDATE_EVALUATION_FAILED,
                "adapter returned an unexpected observation kind",
            )),
            declared: false,
        },
        Err(error) => CandidateObservation {
            descriptor: None,
            observation: None,
            raw: if raw { raw_from_error(&error) } else { None },
            failure: Some(reason_from_error(
                &error,
                reason::CANDIDATE_EVALUATION_FAILED,
            )),
            declared: false,
        },
    }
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

async fn probe_path_declared(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    path: &OptionPath,
    env: &EvalEnvironment,
    deadline: Instant,
    limits: &EvalLimits,
) -> Result<Option<OptionDescriptor>, NodError> {
    let observation = bounded_query(
        surface.query(
            source,
            system,
            &SurfaceQuery::Option {
                path: path.clone(),
                include_descriptor: true,
                include_definitions: false,
            },
            env,
            false,
        ),
        deadline,
        limits.query_timeout_secs,
    )
    .await?;
    match observation {
        Observation::Option { descriptor, .. } => Ok(descriptor),
        _ => Err(NodError::config_layer(
            "config.invalid_result",
            "adapter returned a non-option observation for an option query",
        )),
    }
}

fn state_is_effective(state: &DerivedState) -> bool {
    matches!(
        state,
        DerivedState::EffectiveSole
            | DerivedState::EffectiveMerged
            | DerivedState::EffectiveDefault
            | DerivedState::AlreadySet
            | DerivedState::OverrulesHand { .. }
            | DerivedState::Shadowed { .. }
    )
}

fn status_for_state(state: &DerivedState, observation: Option<&ObservationSummary>) -> CheckStatus {
    if observation.is_none() {
        return CheckStatus::NotEvaluated;
    }
    match state {
        DerivedState::Unprovable { .. } => CheckStatus::Unprovable,
        DerivedState::Invalid { .. }
        | DerivedState::Conflicting { .. }
        | DerivedState::Shadowed { .. } => CheckStatus::Failed,
        _ => CheckStatus::Proven,
    }
}

/// Executes `config_explain`.
pub async fn execute(
    service: &ConfigLayerService,
    request: ExplainRequest,
) -> Result<ExplainReport, ApiError> {
    let deadline = Instant::now() + Duration::from_secs(service.limits.total_timeout_secs.max(1));
    let surface = service.select_surface(request.surface.as_deref())?;
    let capabilities = surface.capabilities();
    let limits = &service.limits;

    let candidate_state = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let env = bounded_query(
        surface.eval_environment(&candidate_state),
        deadline,
        limits.query_timeout_secs,
    )
    .await?;

    let base_input = request
        .base
        .clone()
        .filter(|value| !value.trim().is_empty());
    let mut base_state: Option<SourceState> = None;
    if let Some(base_rev) = &base_input {
        let commit = service
            .source_fetch
            .resolve_revision(&request.repo, base_rev)
            .await?;
        let mut resolved = service
            .source_fetch
            .source_at_revision(&request.repo, &commit)
            .await?;
        resolved.snapshot.revision = commit;
        base_state = Some(resolved);
    }

    let mut candidate_systems = bounded_query(
        surface.discover_systems(&candidate_state, &env),
        deadline,
        limits.query_timeout_secs,
    )
    .await?;
    candidate_systems.sort_by(|left, right| left.name.cmp(&right.name));
    if candidate_systems.is_empty() {
        return Err(ApiError::from(NodError::config_layer(
            "config.no_systems",
            "no systems were discovered on the selected surface",
        )));
    }
    let mut base_by_name: BTreeMap<String, SystemRef> = BTreeMap::new();
    let mut base_discovery_failed = false;
    if let Some(base_source) = &base_state {
        match bounded_query(
            surface.discover_systems(base_source, &env),
            deadline,
            limits.query_timeout_secs,
        )
        .await
        {
            Ok(base_systems) => {
                for system in base_systems {
                    base_by_name.insert(system.name.clone(), system);
                }
            }
            Err(_) => base_discovery_failed = true,
        }
    }
    let candidate_by_name: BTreeMap<String, SystemRef> = candidate_systems
        .iter()
        .map(|system| (system.name.clone(), system.clone()))
        .collect();

    if let Some(requested_system) = &request.system {
        if !candidate_by_name.contains_key(requested_system) {
            return Err(ApiError::from(NodError::config_layer(
                "config.system_not_found",
                format!("system '{requested_system}' was not discovered"),
            ))
            .with_details(json!({ "system": requested_system })));
        }
    }

    let lookup_systems: Vec<SystemRef> = match &request.system {
        Some(name) => vec![candidate_by_name[name].clone()],
        None => candidate_systems.clone(),
    };

    // Resolve exact option or the longest declared value-path prefix.
    let mut resolved_descriptor: Option<OptionDescriptor> = None;
    let mut resolved_path: Option<ConfigPath> = None;
    let mut first_error: Option<NodError> = None;
    for system in &lookup_systems {
        match probe_path_declared(
            surface.as_ref(),
            &candidate_state,
            system,
            &request.option,
            &env,
            deadline,
            limits,
        )
        .await
        {
            Ok(Some(descriptor)) => {
                resolved_descriptor = Some(descriptor);
                resolved_path = Some(ConfigPath::option(request.option.clone()));
                break;
            }
            Ok(None) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if resolved_path.is_none() {
        let mut prefix_len = request.option.len().saturating_sub(1);
        while prefix_len >= 1 && resolved_path.is_none() {
            if let Some(prefix) = request.option.prefix(prefix_len) {
                for system in &lookup_systems {
                    match probe_path_declared(
                        surface.as_ref(),
                        &candidate_state,
                        system,
                        &prefix,
                        &env,
                        deadline,
                        limits,
                    )
                    .await
                    {
                        Ok(Some(descriptor)) if descriptor.value_paths_allowed => {
                            let below = request.option.segments()[prefix_len..].to_vec();
                            let value_path =
                                ValuePath::new(prefix.clone(), below).map_err(ApiError::from)?;
                            resolved_path = Some(ConfigPath::value(value_path));
                            resolved_descriptor = None;
                            break;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                }
            }
            if prefix_len == 1 {
                break;
            }
            prefix_len -= 1;
        }
    }
    let path = match resolved_path {
        Some(path) => path,
        None => {
            if let Some(error) = first_error {
                return Err(error.into());
            }
            let mut details = json!({ "path": request.option.segments() });
            if let Some(system) = &request.system {
                details["system"] = json!(system);
            }
            return Err(ApiError::from(NodError::config_layer(
                "config.option_not_found",
                format!(
                    "option `{}` was not found on the selected systems",
                    request.option.display_dotted()
                ),
            ))
            .with_details(details));
        }
    };

    // Evaluate every discovered system for reach; detailed reports only for
    // the selected system when --on is given.
    let detailed_names: Option<&str> = request.system.as_deref();
    let mut reach_defined: Vec<String> = Vec::new();
    let mut reach_effective: Vec<String> = Vec::new();
    let mut reach_not_evaluated: Vec<ReachNotEvaluated> = Vec::new();
    let mut systems_report: Vec<SystemExplainReport> = Vec::new();
    let mut reach_observations: BTreeMap<String, TargetObservation> = BTreeMap::new();

    for system in &candidate_systems {
        let detailed = detailed_names.is_none_or(|name| name == system.name);
        let candidate = query_candidate(
            surface.as_ref(),
            &candidate_state,
            system,
            &path,
            &env,
            request.raw && detailed,
            deadline,
            limits,
        )
        .await;
        reach_observations.insert(
            system.name.clone(),
            TargetObservation {
                descriptor: candidate.descriptor.clone(),
                observation: candidate.observation.clone(),
            },
        );

        if let Some(ProofReason { code, .. }) = &candidate.failure {
            reach_not_evaluated.push(ReachNotEvaluated {
                system: system.name.clone(),
                reason: candidate
                    .failure
                    .clone()
                    .unwrap_or_else(|| ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED)),
            });
            if detailed {
                systems_report.push(SystemExplainReport {
                    system: system.clone(),
                    status: CheckStatus::NotEvaluated,
                    state: DerivedState::Unprovable {
                        reason: candidate.failure.clone().unwrap_or_else(|| {
                            ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED)
                        }),
                    },
                    observation: None,
                    base_observation: None,
                    raw: if request.raw { candidate.raw } else { None },
                });
            }
            let _ = code;
            continue;
        }
        if !candidate.declared {
            let reason_obj = ProofReason::new(reason::OPTION_NOT_DECLARED);
            reach_not_evaluated.push(ReachNotEvaluated {
                system: system.name.clone(),
                reason: reason_obj.clone(),
            });
            if detailed {
                systems_report.push(SystemExplainReport {
                    system: system.clone(),
                    status: CheckStatus::NotEvaluated,
                    state: DerivedState::Unprovable { reason: reason_obj },
                    observation: candidate.observation,
                    base_observation: None,
                    raw: if request.raw { candidate.raw } else { None },
                });
            }
            continue;
        }
        let observation = candidate.observation.clone();
        if let Some(observation) = &observation {
            if let ValueRepr::Unavailable { reason: Some(code) } = &observation.value {
                if code == reason::REDACTION_UNAVAILABLE {
                    return Err(ApiError::from(NodError::config_layer(
                        "config.secret_redaction_failed",
                        "requested value could not be safely redacted",
                    )));
                }
            }
        }

        let mut base_observation: Option<ObservationSummary> = None;
        let mut base_failure: Option<ProofReason> = None;
        let mut base_raw: Option<RawDetail> = None;
        let mut base_ok = false;
        if let Some(base_source) = &base_state {
            if base_discovery_failed {
                base_failure = Some(ProofReason::new(reason::BASE_EVALUATION_FAILED));
            } else if let Some(base_sys) = base_by_name.get(&system.name) {
                let query = match path.value_path() {
                    Some(value_path) => SurfaceQuery::Value {
                        path: value_path,
                        include_definitions: true,
                    },
                    None => SurfaceQuery::Option {
                        path: path.option.clone(),
                        include_descriptor: true,
                        include_definitions: true,
                    },
                };
                match bounded_query(
                    surface.query(base_source, base_sys, &query, &env, request.raw && detailed),
                    deadline,
                    limits.query_timeout_secs,
                )
                .await
                {
                    Ok(Observation::Option {
                        mut observation,
                        raw,
                        ..
                    }) => {
                        normalize_observation(&mut observation);
                        base_observation = Some(observation);
                        base_raw = raw;
                        base_ok = true;
                    }
                    Ok(Observation::Value {
                        mut observation,
                        raw,
                    }) => {
                        normalize_observation(&mut observation);
                        base_observation = Some(observation);
                        base_raw = raw;
                        base_ok = true;
                    }
                    Ok(_) => {
                        return Err(ApiError::from(NodError::config_layer(
                            "config.invalid_result",
                            "adapter returned an unexpected observation kind",
                        )))
                    }
                    Err(error) => {
                        base_failure =
                            Some(reason_from_error(&error, reason::BASE_EVALUATION_FAILED));
                        if request.raw && detailed {
                            if let Some(raw) = raw_from_error(&error) {
                                base_raw = Some(raw);
                            }
                        }
                    }
                }
            } else {
                base_failure = Some(ProofReason::new(reason::BASE_EVALUATION_FAILED));
            }
        }

        let observation_ref = observation.as_ref();
        let state = match observation_ref {
            Some(observation) => {
                let mut base_view_obs: Option<ObservationSummary> = None;
                let mut base_view_available = false;
                if capabilities.base_view && base_ok {
                    let query = match path.value_path() {
                        Some(value_path) => SurfaceQuery::Value {
                            path: value_path,
                            include_definitions: true,
                        },
                        None => SurfaceQuery::Option {
                            path: path.option.clone(),
                            include_descriptor: true,
                            include_definitions: true,
                        },
                    };
                    if let Ok(Observation::Option {
                        mut observation, ..
                    })
                    | Ok(Observation::Value {
                        mut observation, ..
                    }) = bounded_query(
                        surface.query_base_view(&candidate_state, system, &query, &env, false),
                        deadline,
                        limits.query_timeout_secs,
                    )
                    .await
                    {
                        normalize_observation(&mut observation);
                        base_view_obs = Some(observation);
                        base_view_available = true;
                    }
                }
                nod_domain::config_layer::derive_state(&nod_domain::config_layer::StateInput {
                    candidate: observation,
                    base: base_observation.as_ref(),
                    candidate_base_view: base_view_obs.as_ref(),
                    descriptor: resolved_descriptor.as_ref(),
                    paired: base_state.is_some(),
                    base_view_available,
                    value_path: path.is_value_path(),
                    base_evaluation_failed: base_failure.is_some(),
                    candidate_evaluation_failed: false,
                })
            }
            None => DerivedState::unprovable(reason::CANDIDATE_EVALUATION_FAILED),
        };

        if observation.as_ref().is_some_and(|obs| obs.defined) {
            reach_defined.push(system.name.clone());
        }
        if state_is_effective(&state) {
            reach_effective.push(system.name.clone());
        }
        if detailed {
            let mut raw_acc = RawAccumulator::default();
            if request.raw {
                raw_acc.push(candidate.raw);
                if base_failure.is_some() {
                    // Base failure raw is already a redacted detail when the
                    // adapter returned one.
                    raw_acc.push(base_raw);
                }
            }
            let raw = if request.raw {
                raw_acc.finish(limits.raw_max_bytes as usize)
            } else {
                None
            };
            systems_report.push(SystemExplainReport {
                system: system.clone(),
                status: status_for_state(&state, observation.as_ref()),
                state,
                observation,
                base_observation,
                raw,
            });
        }
    }

    reach_defined.sort();
    reach_effective.sort();
    reach_not_evaluated.sort_by(|left, right| left.system.cmp(&right.system));
    systems_report.sort_by(|left, right| left.system.name.cmp(&right.system.name));

    let coverage = build_coverage(
        surface.surface_id(),
        surface.discovered_via(),
        capabilities,
        surface.unsupported_surfaces(),
        surface.coverage_limitations(),
    );
    let mut preference = Vec::new();
    if let Some(target_option) = path.exact_option() {
        let target_systems: BTreeSet<String> = match &request.system {
            Some(system) => [system.clone()].into_iter().collect(),
            None => candidate_systems
                .iter()
                .map(|system| system.name.clone())
                .collect(),
        };
        if let Some(finding) = preference_from_observations(
            service,
            surface.as_ref(),
            &candidate_state,
            &candidate_systems,
            &target_systems,
            target_option,
            &reach_observations,
            &env,
            deadline,
        )
        .await
        {
            preference.push(finding);
        }
    }
    Ok(ExplainReport {
        schema_version: CONFIG_LAYER_SCHEMA_VERSION,
        path,
        descriptor: resolved_descriptor,
        source: candidate_state.summary(),
        base: base_state.as_ref().map(SourceState::summary),
        environment: env,
        limits: limits.clone(),
        coverage,
        reach: ReachReport {
            defined_on: reach_defined,
            effective_on: reach_effective,
            not_evaluated: reach_not_evaluated,
        },
        systems: systems_report,
        preference,
    })
}
