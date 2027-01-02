//! Application helpers for CFG-4d brings and preference evaluation
//! (spec §22.4 F19–F25). All evaluation stays behind ports; nothing is
//! written or persisted.

use std::collections::{BTreeMap, BTreeSet};

use tokio::time::Instant;

use crate::config_layer::{bounded_query, ConfigLayerService};
use nod_domain::config_brings::{
    alternative_verified, brings_result, classify_brings, comparison_sets, index_candidates,
    repo_alternative_declaration_eligible, AlternativeComparison, AlternativeComparisonResult,
    BringsResult, OptionDiff, RepoAlternative, RepoAlternativeBasis, RepoAlternativeCandidate,
    SystemBringsReport, MAX_ALTERNATIVE_LIST, MAX_REFERENCE_SYSTEMS,
    MAX_REPO_ALTERNATIVE_CANDIDATES, MAX_REPO_ALTERNATIVE_COMPARISONS,
};
use nod_domain::config_intent::{
    admit, derive_id_v2, is_reserved_path, required_schema_version, IntentDocument, IntentOp,
    IntentScope, IntentValue,
};
use nod_domain::config_layer::{
    reason, DeclarationOrigin, DefinitionOwner, EvalEnvironment, Observation, ObservationSummary,
    OptionDescriptor, OptionPath, OptionValueBounds, OptionValuesObservation, ProofReason,
    SourceState, SurfaceQuery, SystemRef, ValueRepr,
};
use nod_domain::config_workspace::NodPath;
use nod_domain::ports::config_layer::SurfaceAdapterPort;

/// Direct intent target paths applied on one system for changed intent ids.
pub(crate) fn direct_paths_for_system(
    base_set: &nod_domain::config_intent::IntentSet,
    candidate_set: &nod_domain::config_intent::IntentSet,
    changed_ids: &[nod_domain::config_intent::IntentId],
    system: &str,
) -> BTreeSet<OptionPath> {
    let mut paths = BTreeSet::new();
    for id in changed_ids {
        for document in base_set.get(id).into_iter().chain(candidate_set.get(id)) {
            if document.scope.systems.iter().any(|name| name == system) {
                if let Some(path) = &document.path {
                    paths.insert(path.clone());
                }
            }
        }
    }
    paths
}

/// Observation pair for one option on one system used by preference checks.
#[derive(Debug, Clone, Default)]
pub(crate) struct TargetObservation {
    /// Option descriptor when declared.
    pub descriptor: Option<OptionDescriptor>,
    /// Option observation summary when available.
    pub observation: Option<ObservationSummary>,
}

/// Computes the option brings part for one in-scope system (F20/F22/F23).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn option_brings_for_system(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    base_source: &SourceState,
    candidate_source: &SourceState,
    base_system: &SystemRef,
    candidate_system: &SystemRef,
    env: &EvalEnvironment,
    direct_paths: &BTreeSet<OptionPath>,
    deadline: Instant,
) -> (BringsResult, Option<OptionDiff>) {
    let timeout = service.limits.closure_timeout_secs;
    let a = match query_definition_index(surface, base_source, base_system, env, deadline, timeout)
        .await
    {
        Ok(index) => index,
        Err(result) => return (result, None),
    };
    let b = match query_definition_index(
        surface,
        candidate_source,
        candidate_system,
        env,
        deadline,
        timeout,
    )
    .await
    {
        Ok(index) => index,
        Err(result) => return (result, None),
    };
    if !a.failed.is_empty() || !b.failed.is_empty() {
        return (
            BringsResult::unprovable(reason::DEFINITION_INDEX_INCOMPLETE),
            None,
        );
    }
    if a.truncated || b.truncated {
        return (
            BringsResult::unprovable(reason::DEFINITION_INDEX_BOUND_EXCEEDED),
            None,
        );
    }
    let candidates = index_candidates(&a, &b, direct_paths);
    let bounds = OptionValueBounds::default();
    let a_values = match query_values(
        surface,
        base_source,
        base_system,
        &candidates.a_value_paths,
        &bounds,
        false,
        &[],
        env,
        deadline,
        timeout,
    )
    .await
    {
        Ok(values) => values,
        Err(result) => return (result, None),
    };
    let b_values = match query_values(
        surface,
        candidate_source,
        candidate_system,
        &candidates.b_value_paths,
        &bounds,
        false,
        &[],
        env,
        deadline,
        timeout,
    )
    .await
    {
        Ok(values) => values,
        Err(result) => return (result, None),
    };
    let classification = classify_brings(
        &candidates,
        &a_values,
        &b_values,
        &base_source.snapshot.source_path.display().to_string(),
        &candidate_source.snapshot.source_path.display().to_string(),
    );
    let result = brings_result(&a, &b, &candidates, &classification);
    (result, Some(classification.diff))
}

#[allow(clippy::too_many_arguments)]
async fn query_definition_index(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    env: &EvalEnvironment,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<nod_domain::config_layer::DefinitionIndexObservation, BringsResult> {
    let query = SurfaceQuery::DefinitionIndex {
        counterfactual: Vec::new(),
    };
    match bounded_query(
        surface.query(source, system, &query, env, false),
        deadline,
        timeout_secs,
    )
    .await
    {
        Ok(Observation::DefinitionIndex(observation)) => Ok(observation),
        Ok(_) => Err(BringsResult::not_evaluated(
            reason::DEFINITION_INDEX_UNAVAILABLE,
        )),
        Err(error) => Err(map_index_error(&error)),
    }
}

fn map_index_error(error: &nod_domain::errors::NodError) -> BringsResult {
    if let nod_domain::errors::NodError::ConfigLayer { code, .. } = error {
        match code.as_str() {
            "config.evaluation_timeout" => BringsResult::not_evaluated(reason::TIMEOUT),
            "config.invalid_result" => {
                BringsResult::unprovable(reason::DEFINITION_INDEX_BOUND_EXCEEDED)
            }
            _ => BringsResult::not_evaluated(reason::DEFINITION_INDEX_UNAVAILABLE),
        }
    } else {
        BringsResult::not_evaluated(reason::DEFINITION_INDEX_UNAVAILABLE)
    }
}

#[allow(clippy::too_many_arguments)]
async fn query_values(
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    system: &SystemRef,
    paths: &[OptionPath],
    bounds: &OptionValueBounds,
    base_view: bool,
    counterfactual: &[IntentDocument],
    env: &EvalEnvironment,
    deadline: Instant,
    timeout_secs: u64,
) -> Result<OptionValuesObservation, BringsResult> {
    if paths.is_empty() {
        return Ok(OptionValuesObservation {
            entries: Vec::new(),
            evaluations: 0,
        });
    }
    let query = SurfaceQuery::OptionValues {
        paths: paths.to_vec(),
        bounds: bounds.clone(),
        counterfactual: counterfactual.to_vec(),
    };
    let result = if base_view {
        bounded_query(
            surface.query_base_view(source, system, &query, env, false),
            deadline,
            timeout_secs,
        )
        .await
    } else {
        bounded_query(
            surface.query(source, system, &query, env, false),
            deadline,
            timeout_secs,
        )
        .await
    };
    match result {
        Ok(Observation::OptionValues(observation)) => Ok(observation),
        Ok(_) => Err(BringsResult::unprovable(reason::OPTION_VALUES_INCOMPLETE)),
        Err(error) => match error {
            nod_domain::errors::NodError::ConfigLayer { code, .. }
                if code == "config.evaluation_timeout" =>
            {
                Err(BringsResult::not_evaluated(reason::TIMEOUT))
            }
            _ => Err(BringsResult::unprovable(reason::OPTION_VALUES_INCOMPLETE)),
        },
    }
}

/// Prefetches target option observations via per-path `Option` queries on P
/// base view for target systems and up to 16 other discovered systems.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prefetch_target_observations(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    discovered: &[SystemRef],
    target_systems: &BTreeSet<String>,
    target: &OptionPath,
    env: &EvalEnvironment,
    deadline: Instant,
    base_view: bool,
) -> BTreeMap<String, TargetObservation> {
    let mut by_name: BTreeMap<String, SystemRef> = BTreeMap::new();
    for system in discovered {
        by_name
            .entry(system.name.clone())
            .or_insert_with(|| system.clone());
    }
    let mut names: Vec<String> = Vec::new();
    for name in target_systems {
        if by_name.contains_key(name) {
            names.push(name.clone());
        }
    }
    let others: Vec<String> = by_name
        .keys()
        .filter(|name| !target_systems.contains(*name))
        .take(MAX_REFERENCE_SYSTEMS)
        .cloned()
        .collect();
    names.extend(others);
    names.sort();
    names.dedup();
    let query = SurfaceQuery::Option {
        path: target.clone(),
        include_descriptor: true,
        include_definitions: true,
    };
    let mut observations = BTreeMap::new();
    for name in names {
        let Some(system) = by_name.get(&name) else {
            continue;
        };
        let future = if base_view {
            surface.query_base_view(source, system, &query, env, false)
        } else {
            surface.query(source, system, &query, env, false)
        };
        if let Ok(Observation::Option {
            descriptor,
            mut observation,
            ..
        }) = bounded_query(future, deadline, service.limits.query_timeout_secs).await
        {
            nod_domain::config_layer::sort_definitions(&mut observation.definitions);
            observations.insert(
                name,
                TargetObservation {
                    descriptor,
                    observation: Some(observation),
                },
            );
        }
    }
    observations
}

/// Computes one repo-alternative finding from per-system target observations
/// plus one RepoOptionIndex query and two OptionValues calls (F24).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn preference_from_observations(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    discovered: &[SystemRef],
    target_systems: &BTreeSet<String>,
    target: &OptionPath,
    observations: &BTreeMap<String, TargetObservation>,
    env: &EvalEnvironment,
    deadline: Instant,
) -> Option<RepoAlternative> {
    if target_systems.is_empty() {
        return None;
    }
    let by_name: BTreeMap<String, SystemRef> = discovered
        .iter()
        .cloned()
        .map(|system| (system.name.clone(), system))
        .collect();
    let mut origins: Vec<DeclarationOrigin> = Vec::new();
    for system_name in target_systems {
        if let Some(descriptor) = observations
            .get(system_name)
            .and_then(|entry| entry.descriptor.as_ref())
        {
            if let Some(origin) = descriptor.declared_in {
                origins.push(origin);
            }
        }
    }
    let any_external_or_mixed = origins.iter().any(|origin| origin.is_external_or_mixed());
    let all_repo_owned = !origins.is_empty() && origins.iter().all(|origin| origin.is_repo_side());
    if !any_external_or_mixed || all_repo_owned {
        return None;
    }
    // If the repo module is already active on a target (hand-owned repo
    // definition visible), existing overrules/shadowed states cover it.
    for system_name in target_systems {
        if let Some(observation) = observations
            .get(system_name)
            .and_then(|entry| entry.observation.as_ref())
        {
            if nod_domain::config_layer::winning_definitions(observation)
                .into_iter()
                .any(|definition| {
                    definition.owner == DefinitionOwner::Hand
                        && definition
                            .file
                            .as_deref()
                            .is_some_and(|file| hand_repo_file(file, &service.intents_dir))
                })
            {
                return None;
            }
        }
    }
    // Reference search: up to 16 other discovered systems sorted by name,
    // keeping winning hand repo definitions outside intents and NodPath.
    let mut other_names: Vec<String> = by_name
        .keys()
        .filter(|name| !target_systems.contains(*name))
        .take(MAX_REFERENCE_SYSTEMS)
        .cloned()
        .collect();
    other_names.sort();
    let mut reference_systems: Vec<String> = Vec::new();
    let mut reference_files: BTreeSet<String> = BTreeSet::new();
    for name in other_names {
        let Some(entry) = observations.get(&name) else {
            continue;
        };
        let Some(observation) = entry.observation.as_ref() else {
            continue;
        };
        let mut found = false;
        for definition in nod_domain::config_layer::winning_definitions(observation) {
            if definition.owner == DefinitionOwner::Hand {
                if let Some(file) = definition.file.as_deref() {
                    if hand_repo_file(file, &service.intents_dir) {
                        reference_files.insert(file.to_string());
                        found = true;
                    }
                }
            }
        }
        if found {
            reference_systems.push(name);
        }
    }
    if reference_systems.is_empty() || reference_files.is_empty() {
        return None;
    }
    reference_systems.sort();
    reference_systems.dedup();
    let reference_files: Vec<String> = reference_files.into_iter().collect();
    let first_reference = reference_systems.first()?;
    let reference_system = by_name.get(first_reference)?;
    let target_system_name = target_systems.iter().next()?;
    let target_system = by_name.get(target_system_name)?;
    let timeout = service.limits.closure_timeout_secs;

    // One metadata-only RepoOptionIndex query on the first reference system.
    let index = match bounded_query(
        surface.query(
            source,
            reference_system,
            &SurfaceQuery::RepoOptionIndex,
            env,
            false,
        ),
        deadline,
        timeout,
    )
    .await
    {
        Ok(Observation::RepoOptionIndex(index)) => index,
        _ => return None,
    };
    let mut same_file: Vec<&nod_domain::config_layer::RepoOptionIndexEntry> = Vec::new();
    let mut repo_only: Vec<&nod_domain::config_layer::RepoOptionIndexEntry> = Vec::new();
    for entry in &index.entries {
        if repo_alternative_declaration_eligible(nod_domain::config_layer::declaration_origin(
            &entry.files,
        )) && scalar_type_token(&entry.type_name)
        {
            if entry
                .files
                .iter()
                .any(|file| reference_files.iter().any(|reference| reference == file))
            {
                same_file.push(entry);
            } else {
                repo_only.push(entry);
            }
        }
    }
    same_file.sort_by(|left, right| left.path.cmp(&right.path));
    repo_only.sort_by(|left, right| left.path.cmp(&right.path));
    let (mut pool, basis) = if !same_file.is_empty() {
        (same_file, RepoAlternativeBasis::SameFileDeclaration)
    } else {
        (repo_only, RepoAlternativeBasis::RepoDefinitionOnly)
    };
    pool.truncate(MAX_REPO_ALTERNATIVE_CANDIDATES);
    if pool.is_empty() {
        return None;
    }
    let mut paths: Vec<OptionPath> = pool.iter().map(|entry| entry.path.clone()).collect();
    paths.sort();
    paths.dedup();
    let bounds = OptionValueBounds::default();
    let reference_values = query_values(
        surface,
        source,
        reference_system,
        &paths,
        &bounds,
        false,
        &[],
        env,
        deadline,
        timeout,
    )
    .await
    .ok()?;
    let target_values = query_values(
        surface,
        source,
        target_system,
        &paths,
        &bounds,
        true,
        &[],
        env,
        deadline,
        timeout,
    )
    .await
    .ok()?;
    let reference_map: BTreeMap<&OptionPath, &nod_domain::config_layer::OptionValueEntry> =
        reference_values
            .entries
            .iter()
            .map(|entry| (&entry.path, entry))
            .collect();
    let target_map: BTreeMap<&OptionPath, &nod_domain::config_layer::OptionValueEntry> =
        target_values
            .entries
            .iter()
            .map(|entry| (&entry.path, entry))
            .collect();
    let mut candidates: Vec<RepoAlternativeCandidate> = Vec::new();
    for entry in pool {
        let Some(reference_entry) = reference_map.get(&entry.path) else {
            continue;
        };
        let Some(target_entry) = target_map.get(&entry.path) else {
            continue;
        };
        if !reference_entry.present || !target_entry.present {
            continue;
        }
        let (
            ValueRepr::Json {
                value: reference_value,
            },
            ValueRepr::Json {
                value: target_value,
            },
        ) = (&reference_entry.value, &target_entry.value)
        else {
            continue;
        };
        if !nod_domain::config_brings::bool_or_scalar_guard(&entry.type_name, reference_value)
            || !nod_domain::config_brings::bool_or_scalar_guard(&entry.type_name, target_value)
        {
            continue;
        }
        if !nod_domain::config_brings::candidate_values_eligible(reference_value, target_value) {
            continue;
        }
        if !nod_domain::config_brings::candidate_not_secret(
            reference_value,
            target_value,
            service.redaction_rules(),
        ) {
            continue;
        }
        candidates.push(RepoAlternativeCandidate {
            path: entry.path.clone(),
            type_name: entry.type_name.clone(),
            value_on_reference: reference_value.clone(),
            value_on_target: target_value.clone(),
        });
    }
    if candidates.is_empty() {
        return None;
    }
    Some(RepoAlternative {
        target_path: target.clone(),
        reference_systems,
        reference_files,
        candidates,
        basis,
        comparison: None,
    })
}

fn hand_repo_file(file: &str, intents_dir: &str) -> bool {
    if !nod_domain::config_layer::is_repo_origin_file(file) || NodPath::parse(file).is_ok() {
        return false;
    }
    let prefix = intents_dir.trim_matches('/');
    !(!prefix.is_empty() && (file == prefix || file.starts_with(&format!("{prefix}/"))))
}

fn scalar_type_token(type_name: &str) -> bool {
    let lower = type_name.to_ascii_lowercase();
    !(lower.contains("listof")
        || lower.contains("attrsof")
        || lower.contains("freeform")
        || lower.contains("submodule")
        || lower.contains("package")
        || lower.contains("function"))
}

/// Computes opt-in alternative comparisons for preference findings (F25).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_alternative_comparisons(
    service: &ConfigLayerService,
    surface: &dyn SurfaceAdapterPort,
    source: &SourceState,
    discovered: &[SystemRef],
    findings: &mut [RepoAlternative],
    target_scopes: &BTreeMap<OptionPath, BTreeSet<String>>,
    brings_systems: &[SystemBringsReport],
    env: &EvalEnvironment,
    deadline: Instant,
) {
    let by_name: BTreeMap<String, SystemRef> = discovered
        .iter()
        .cloned()
        .map(|system| (system.name.clone(), system))
        .collect();
    for finding in findings.iter_mut() {
        let Some(target_systems) = target_scopes.get(&finding.target_path) else {
            continue;
        };
        let Some(target_name) = target_systems.iter().next() else {
            continue;
        };
        let Some(target_system) = by_name.get(target_name) else {
            continue;
        };
        let timeout = service.limits.closure_timeout_secs;
        let p_index = match bounded_query(
            surface.query_base_view(
                source,
                target_system,
                &SurfaceQuery::DefinitionIndex {
                    counterfactual: Vec::new(),
                },
                env,
                false,
            ),
            deadline,
            timeout,
        )
        .await
        {
            Ok(Observation::DefinitionIndex(index)) => index,
            Ok(_) => continue,
            Err(error) => {
                finding.comparison = Some(AlternativeComparison::refused(
                    None,
                    comparison_error_result(&error),
                ));
                continue;
            }
        };
        let original_diff = brings_systems
            .iter()
            .find(|system| &system.system == target_name)
            .and_then(|system| system.option_diff.as_ref());
        let original_paths: BTreeSet<OptionPath> = original_diff
            .map(|diff| diff.changed_paths())
            .unwrap_or_default();
        let expected_value = original_diff.and_then(|diff| {
            diff.added
                .iter()
                .chain(diff.modified.iter())
                .find(|entry| entry.path == finding.target_path)
                .and_then(|entry| entry.candidate_value.as_ref())
                .and_then(|value| match value {
                    ValueRepr::Json { value } => Some(value.clone()),
                    _ => None,
                })
        });
        let candidate_list: Vec<RepoAlternativeCandidate> = finding.candidates.clone();
        let mut comparison: Option<AlternativeComparison> = None;
        let mut refused_indices: Vec<usize> = Vec::new();
        for (candidate_index, candidate) in candidate_list
            .iter()
            .enumerate()
            .take(MAX_REPO_ALTERNATIVE_COMPARISONS)
        {
            let ValueRepr::Json {
                value: alternative_value,
            } = ValueRepr::json(candidate.value_on_reference.clone())
            else {
                unreachable!()
            };
            if !nod_domain::config_brings::value_is_serializable_scalar(&alternative_value) {
                record_refusal(
                    &mut comparison,
                    &candidate.path,
                    AlternativeComparisonResult::AlternativeValueUnrepresentable,
                );
                refused_indices.push(candidate_index);
                continue;
            }
            if service
                .redaction_rules()
                .value_contains_secret_in_values(&alternative_value)
            {
                record_refusal(
                    &mut comparison,
                    &candidate.path,
                    AlternativeComparisonResult::AlternativeNotAdmissible,
                );
                refused_indices.push(candidate_index);
                continue;
            }
            let reserved = is_reserved_path(&candidate.path, &surface.reserved_prefixes());
            if reserved {
                record_refusal(
                    &mut comparison,
                    &candidate.path,
                    AlternativeComparisonResult::AlternativeNotAdmissible,
                );
                refused_indices.push(candidate_index);
                continue;
            }
            let admissibility_query = SurfaceQuery::Admissibility {
                path: candidate.path.clone(),
                op: IntentOp::Set,
                value: IntentValue::literal(alternative_value.clone()),
            };
            let admissible = match bounded_query(
                surface.query_base_view(source, target_system, &admissibility_query, env, false),
                deadline,
                timeout,
            )
            .await
            {
                Ok(Observation::Admissibility(observation)) => admit(
                    IntentOp::Set,
                    &alternative_value,
                    &observation,
                    observation.base_priority,
                    false,
                )
                .is_ok(),
                _ => false,
            };
            if !admissible {
                record_refusal(
                    &mut comparison,
                    &candidate.path,
                    AlternativeComparisonResult::AlternativeNotAdmissible,
                );
                refused_indices.push(candidate_index);
                continue;
            }
            let Some(transient) = transient_set_document(
                &candidate.path,
                &alternative_value,
                target_name,
                surface.surface_id(),
            ) else {
                record_refusal(
                    &mut comparison,
                    &candidate.path,
                    AlternativeComparisonResult::AlternativeValueUnrepresentable,
                );
                refused_indices.push(candidate_index);
                continue;
            };
            let alt_index = match bounded_query(
                surface.query_base_view(
                    source,
                    target_system,
                    &SurfaceQuery::DefinitionIndex {
                        counterfactual: vec![transient.clone()],
                    },
                    env,
                    false,
                ),
                deadline,
                timeout,
            )
            .await
            {
                Ok(Observation::DefinitionIndex(index)) => index,
                Ok(_) => {
                    comparison = Some(AlternativeComparison::new(
                        Some(candidate.path.clone()),
                        false,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        AlternativeComparisonResult::Unprovable {
                            reason: ProofReason::new(reason::DEFINITION_INDEX_UNAVAILABLE),
                        },
                    ));
                    break;
                }
                Err(error) => {
                    comparison = Some(AlternativeComparison::new(
                        Some(candidate.path.clone()),
                        false,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        comparison_error_result(&error),
                    ));
                    break;
                }
            };
            if !p_index.failed.is_empty() || !alt_index.failed.is_empty() {
                comparison = Some(AlternativeComparison::new(
                    Some(candidate.path.clone()),
                    false,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    AlternativeComparisonResult::Unprovable {
                        reason: ProofReason::new(reason::DEFINITION_INDEX_INCOMPLETE),
                    },
                ));
                break;
            }
            if p_index.truncated || alt_index.truncated {
                comparison = Some(AlternativeComparison::new(
                    Some(candidate.path.clone()),
                    false,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    AlternativeComparisonResult::Unprovable {
                        reason: ProofReason::new(reason::DEFINITION_INDEX_BOUND_EXCEEDED),
                    },
                ));
                break;
            }
            let direct: BTreeSet<OptionPath> =
                [finding.target_path.clone(), candidate.path.clone()]
                    .into_iter()
                    .collect();
            let candidates_alt = index_candidates(&p_index, &alt_index, &direct);
            let bounds = OptionValueBounds::default();
            let p_values = match query_values(
                surface,
                source,
                target_system,
                &candidates_alt.a_value_paths,
                &bounds,
                true,
                &[],
                env,
                deadline,
                timeout,
            )
            .await
            {
                Ok(values) => values,
                Err(result) => {
                    comparison = Some(AlternativeComparison::new(
                        Some(candidate.path.clone()),
                        false,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        result_to_comparison_result(&result),
                    ));
                    break;
                }
            };
            let alt_values = match query_values(
                surface,
                source,
                target_system,
                &candidates_alt.b_value_paths,
                &bounds,
                true,
                std::slice::from_ref(&transient),
                env,
                deadline,
                timeout,
            )
            .await
            {
                Ok(values) => values,
                Err(result) => {
                    comparison = Some(AlternativeComparison::new(
                        Some(candidate.path.clone()),
                        false,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        result_to_comparison_result(&result),
                    ));
                    break;
                }
            };
            let source_path = source.snapshot.source_path.display().to_string();
            let classification = classify_brings(
                &candidates_alt,
                &p_values,
                &alt_values,
                &source_path,
                &source_path,
            );
            let result = brings_result(&p_index, &alt_index, &candidates_alt, &classification);
            let verified = expected_value.as_ref().is_some_and(|expected| {
                alternative_verified(&classification.diff, &finding.target_path, expected)
            });
            let alternative_paths = classification.diff.changed_paths();
            let (common, bypassed, extra) =
                comparison_sets(&original_paths, &alternative_paths, MAX_ALTERNATIVE_LIST);
            let result = match result {
                BringsResult::Proven => {
                    if verified {
                        AlternativeComparisonResult::Verified
                    } else {
                        AlternativeComparisonResult::NotVerified
                    }
                }
                BringsResult::Unprovable { reason: reason_obj } => {
                    AlternativeComparisonResult::Unprovable { reason: reason_obj }
                }
                BringsResult::NotEvaluated { reason: reason_obj } => {
                    AlternativeComparisonResult::NotEvaluated { reason: reason_obj }
                }
            };
            let next = AlternativeComparison::new(
                Some(candidate.path.clone()),
                verified,
                common,
                bypassed,
                extra,
                result,
            );
            if verified || comparison.as_ref().is_none_or(comparison_is_refusal) {
                comparison = Some(next);
            }
            if verified {
                break;
            }
        }
        if !refused_indices.is_empty() {
            let refused: BTreeSet<usize> = refused_indices.iter().copied().collect();
            let mut index = 0usize;
            finding.candidates.retain(|_| {
                let keep = !refused.contains(&index);
                index += 1;
                keep
            });
        }
        if comparison.is_some() {
            finding.comparison = comparison;
        }
    }
}

fn comparison_is_refusal(comparison: &AlternativeComparison) -> bool {
    matches!(
        comparison.result,
        AlternativeComparisonResult::AlternativeNotAdmissible
            | AlternativeComparisonResult::AlternativeValueUnrepresentable
    )
}

fn record_refusal(
    slot: &mut Option<AlternativeComparison>,
    candidate: &OptionPath,
    result: AlternativeComparisonResult,
) {
    if slot
        .as_ref()
        .is_some_and(|existing| !comparison_is_refusal(existing))
    {
        return;
    }
    *slot = Some(AlternativeComparison::refused(
        Some(candidate.clone()),
        result,
    ));
}

fn transient_set_document(
    path: &OptionPath,
    value: &serde_json::Value,
    system: &str,
    surface_id: &str,
) -> Option<IntentDocument> {
    let scope = IntentScope::new(vec![system.to_string()]);
    let id = derive_id_v2(IntentOp::Set, Some(path), None, &scope);
    let mut document = IntentDocument {
        schema_version: 1,
        id,
        surface: surface_id.to_string(),
        scope,
        path: Some(path.clone()),
        op: IntentOp::Set,
        value: Some(IntentValue::literal(value.clone())),
        reason: "CFG-4D alternative comparison".to_string(),
        actor: "user:nod".to_string(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    };
    document.schema_version = required_schema_version(&document);
    Some(document)
}

fn comparison_error_result(error: &nod_domain::errors::NodError) -> AlternativeComparisonResult {
    if let nod_domain::errors::NodError::ConfigLayer { code, .. } = error {
        match code.as_str() {
            "config.evaluation_timeout" => AlternativeComparisonResult::NotEvaluated {
                reason: ProofReason::new(reason::TIMEOUT),
            },
            "config.invalid_result" => AlternativeComparisonResult::Unprovable {
                reason: ProofReason::new(reason::DEFINITION_INDEX_BOUND_EXCEEDED),
            },
            _ => AlternativeComparisonResult::NotEvaluated {
                reason: ProofReason::new(reason::DEFINITION_INDEX_UNAVAILABLE),
            },
        }
    } else {
        AlternativeComparisonResult::NotEvaluated {
            reason: ProofReason::new(reason::DEFINITION_INDEX_UNAVAILABLE),
        }
    }
}

fn result_to_comparison_result(result: &BringsResult) -> AlternativeComparisonResult {
    match result {
        BringsResult::Proven => AlternativeComparisonResult::NotVerified,
        BringsResult::Unprovable { reason: reason_obj } => {
            AlternativeComparisonResult::Unprovable {
                reason: reason_obj.clone(),
            }
        }
        BringsResult::NotEvaluated { reason: reason_obj } => {
            AlternativeComparisonResult::NotEvaluated {
                reason: reason_obj.clone(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_brings::BringsAttribution;
    use nod_domain::config_layer::{
        DeclarationOrigin, Definition, DefinitionIndexObservation, DefinitionOwner,
        EvalEnvironment, IndexFailure, Observation, OptionValueEntry, OptionValuesObservation,
        RedactionRules, RepoOptionIndexEntry, RepoOptionIndexObservation, SurfaceCapabilities,
        ValueRepr,
    };
    use nod_domain::gitops::SourceSnapshot;
    use nod_domain::ports::config_layer::SourceFetchPort;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn path(segments: &[&str]) -> OptionPath {
        OptionPath::new(segments.iter().map(|segment| segment.to_string())).unwrap()
    }

    struct DummySource;

    #[async_trait::async_trait]
    impl SourceFetchPort for DummySource {
        async fn resolve_revision(&self, _: &Path, _: &str) -> Result<String, NodError> {
            Err(NodError::internal("not used"))
        }

        async fn source_at_revision(&self, _: &Path, _: &str) -> Result<SourceState, NodError> {
            Err(NodError::internal("not used"))
        }

        async fn working_tree_source(&self, _: &Path) -> Result<SourceState, NodError> {
            Err(NodError::internal("not used"))
        }
    }

    use nod_domain::errors::NodError;
    use std::path::Path;

    struct FakeSurface {
        base_index: Mutex<Result<DefinitionIndexObservation, NodError>>,
        cand_index: Mutex<Result<DefinitionIndexObservation, NodError>>,
        base_values: Mutex<BTreeMap<OptionPath, ValueRepr>>,
        cand_values: Mutex<BTreeMap<OptionPath, ValueRepr>>,
        repo_index: Mutex<Result<RepoOptionIndexObservation, NodError>>,
        index_calls: AtomicUsize,
        value_calls: AtomicUsize,
        last_value_path_count: AtomicUsize,
        base_view_value_uses_base: std::sync::atomic::AtomicBool,
    }

    impl FakeSurface {
        fn new() -> Self {
            Self {
                base_index: Mutex::new(Ok(DefinitionIndexObservation {
                    entries: Vec::new(),
                    scanned: 0,
                    skipped_internal: 0,
                    truncated: false,
                    failed: Vec::new(),
                })),
                cand_index: Mutex::new(Ok(DefinitionIndexObservation {
                    entries: Vec::new(),
                    scanned: 0,
                    skipped_internal: 0,
                    truncated: false,
                    failed: Vec::new(),
                })),
                base_values: Mutex::new(BTreeMap::new()),
                cand_values: Mutex::new(BTreeMap::new()),
                repo_index: Mutex::new(Err(NodError::config_layer(
                    "config.query_unsupported",
                    "unconfigured repo index",
                ))),
                index_calls: AtomicUsize::new(0),
                value_calls: AtomicUsize::new(0),
                last_value_path_count: AtomicUsize::new(0),
                base_view_value_uses_base: std::sync::atomic::AtomicBool::new(true),
            }
        }

        fn option_values(
            &self,
            source: &SourceState,
            paths: &[OptionPath],
            base_view: bool,
        ) -> Result<Observation, NodError> {
            self.value_calls.fetch_add(1, Ordering::SeqCst);
            self.last_value_path_count
                .store(paths.len(), Ordering::SeqCst);
            let use_base = if base_view {
                self.base_view_value_uses_base.load(Ordering::SeqCst)
            } else {
                source.snapshot.revision.starts_with("base")
            };
            let map = if use_base {
                self.base_values.lock().unwrap()
            } else {
                self.cand_values.lock().unwrap()
            };
            let entries = paths
                .iter()
                .map(|path| match map.get(path) {
                    Some(value) => OptionValueEntry {
                        path: path.clone(),
                        present: true,
                        value: value.clone(),
                        value_truncated: false,
                    },
                    None => OptionValueEntry {
                        path: path.clone(),
                        present: false,
                        value: ValueRepr::unavailable("option_not_declared"),
                        value_truncated: false,
                    },
                })
                .collect();
            Ok(Observation::OptionValues(OptionValuesObservation {
                entries,
                evaluations: 1,
            }))
        }
    }

    #[async_trait::async_trait]
    impl SurfaceAdapterPort for FakeSurface {
        fn surface_id(&self) -> &str {
            "nixos"
        }

        fn capabilities(&self) -> SurfaceCapabilities {
            SurfaceCapabilities {
                base_view: true,
                structural_marker: false,
                per_instance_origin: false,
                structured_types: true,
                hidden_systems: false,
            }
        }

        async fn eval_environment(&self, _: &SourceState) -> Result<EvalEnvironment, NodError> {
            Ok(EvalEnvironment::default())
        }

        async fn discover_systems(
            &self,
            _: &SourceState,
            _: &EvalEnvironment,
        ) -> Result<Vec<SystemRef>, NodError> {
            Ok(Vec::new())
        }

        async fn query(
            &self,
            source: &SourceState,
            _system: &SystemRef,
            query: &SurfaceQuery,
            _env: &EvalEnvironment,
            _raw: bool,
        ) -> Result<Observation, NodError> {
            match query {
                SurfaceQuery::DefinitionIndex { .. } => {
                    self.index_calls.fetch_add(1, Ordering::SeqCst);
                    let guard = if source.snapshot.revision.starts_with("base") {
                        self.base_index.lock().unwrap()
                    } else {
                        self.cand_index.lock().unwrap()
                    };
                    guard
                        .as_ref()
                        .map(|index| Observation::DefinitionIndex(index.clone()))
                        .map_err(Clone::clone)
                }
                SurfaceQuery::OptionValues { paths, .. } => {
                    self.option_values(source, paths, false)
                }
                SurfaceQuery::RepoOptionIndex => self
                    .repo_index
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|index| Observation::RepoOptionIndex(index.clone()))
                    .map_err(Clone::clone),
                _ => Err(NodError::config_layer(
                    "config.query_unsupported",
                    "fake query not implemented",
                )),
            }
        }

        async fn query_base_view(
            &self,
            source: &SourceState,
            _system: &SystemRef,
            query: &SurfaceQuery,
            _env: &EvalEnvironment,
            _raw: bool,
        ) -> Result<Observation, NodError> {
            match query {
                SurfaceQuery::OptionValues { paths, .. } => self.option_values(source, paths, true),
                SurfaceQuery::DefinitionIndex { .. } => {
                    self.index_calls.fetch_add(1, Ordering::SeqCst);
                    self.base_index
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|index| Observation::DefinitionIndex(index.clone()))
                        .map_err(Clone::clone)
                }
                _ => Err(NodError::config_layer(
                    "config.query_unsupported",
                    "fake base query not implemented",
                )),
            }
        }
    }

    fn source(revision: &str) -> SourceState {
        SourceState {
            snapshot: SourceSnapshot {
                revision: revision.to_string(),
                source_path: PathBuf::from(format!("/tmp/{revision}")),
                digest: None,
                pinned: false,
            },
            dirty: false,
            untracked_count: 0,
            untracked_included: false,
            tree: None,
        }
    }

    fn system(name: &str) -> SystemRef {
        SystemRef {
            surface_id: "nixos".to_string(),
            name: name.to_string(),
            closure_attr: format!("nixosConfigurations.{name}.config.system.build.toplevel"),
        }
    }

    fn index_entry(
        path: &[&str],
        count: u32,
        digest: &str,
    ) -> nod_domain::config_layer::DefinitionIndexEntry {
        nod_domain::config_layer::DefinitionIndexEntry {
            path: OptionPath::new(path.iter().map(|s| s.to_string())).unwrap(),
            highest_prio: 100,
            definition_count: count,
            files: Vec::new(),
            files_total: count,
            files_digest: digest.to_string(),
            declared_in: Some(DeclarationOrigin::Repo),
            declaration_files: Vec::new(),
        }
    }

    fn service() -> ConfigLayerService {
        ConfigLayerService::new(
            Arc::new(DummySource),
            Vec::new(),
            "nod/intents",
            nod_domain::config_layer::EvalLimits::default(),
        )
        .with_redaction_rules(RedactionRules::default())
    }

    #[tokio::test]
    async fn option_brings_proven_and_value_incomplete_and_errors() {
        let surface = FakeSurface::new();
        *surface.base_index.lock().unwrap() = Ok(DefinitionIndexObservation {
            entries: vec![index_entry(&["x"], 1, "d1")],
            scanned: 1,
            skipped_internal: 0,
            truncated: false,
            failed: Vec::new(),
        });
        *surface.cand_index.lock().unwrap() = Ok(DefinitionIndexObservation {
            entries: vec![index_entry(&["x"], 2, "d2")],
            scanned: 1,
            skipped_internal: 0,
            truncated: false,
            failed: Vec::new(),
        });
        surface
            .base_values
            .lock()
            .unwrap()
            .insert(path(&["x"]), ValueRepr::json(serde_json::json!(1)));
        surface
            .cand_values
            .lock()
            .unwrap()
            .insert(path(&["x"]), ValueRepr::json(serde_json::json!(2)));
        let direct: BTreeSet<OptionPath> = [path(&["x"])].into_iter().collect();
        let svc = service();
        let env = EvalEnvironment::default();
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let (result, diff) = option_brings_for_system(
            &svc,
            &surface,
            &source("base"),
            &source("cand"),
            &system("alpha"),
            &system("alpha"),
            &env,
            &direct,
            deadline,
        )
        .await;
        assert_eq!(result, BringsResult::Proven);
        let diff = diff.expect("diff");
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].path, path(&["x"]));
        assert_eq!(diff.modified[0].attribution, BringsAttribution::Direct);
        assert_eq!(diff.coverage, "explicit_definition_changes");
        assert_eq!(surface.index_calls.load(Ordering::SeqCst), 2);
        assert_eq!(surface.value_calls.load(Ordering::SeqCst), 2);

        // Value aborted -> listed modified with unavailable value + incomplete.
        surface
            .cand_values
            .lock()
            .unwrap()
            .insert(path(&["x"]), ValueRepr::unavailable("value_query_aborted"));
        let (result, diff) = option_brings_for_system(
            &svc,
            &surface,
            &source("base"),
            &source("cand"),
            &system("alpha"),
            &system("alpha"),
            &env,
            &direct,
            deadline,
        )
        .await;
        assert_eq!(
            result,
            BringsResult::unprovable(reason::OPTION_VALUES_INCOMPLETE)
        );
        let diff = diff.expect("diff");
        assert!(matches!(
            diff.modified[0].candidate_value,
            Some(ValueRepr::Unavailable { .. })
        ));

        // Index failed namespace -> unprovable definition_index_incomplete,
        // no value query.
        *surface.cand_index.lock().unwrap() = Ok(DefinitionIndexObservation {
            entries: Vec::new(),
            scanned: 0,
            skipped_internal: 0,
            truncated: false,
            failed: vec![IndexFailure {
                namespace: "services".into(),
            }],
        });
        let values_before = surface.value_calls.load(Ordering::SeqCst);
        let (result, diff) = option_brings_for_system(
            &svc,
            &surface,
            &source("base"),
            &source("cand"),
            &system("alpha"),
            &system("alpha"),
            &env,
            &BTreeSet::new(),
            deadline,
        )
        .await;
        assert_eq!(
            result,
            BringsResult::unprovable(reason::DEFINITION_INDEX_INCOMPLETE)
        );
        assert!(diff.is_none());
        assert_eq!(surface.value_calls.load(Ordering::SeqCst), values_before);

        // Timeout vs unavailable index error classes.
        *surface.cand_index.lock().unwrap() = Err(NodError::config_layer(
            "config.evaluation_timeout",
            "timed out",
        ));
        let (result, _) = option_brings_for_system(
            &svc,
            &surface,
            &source("base"),
            &source("cand"),
            &system("alpha"),
            &system("alpha"),
            &env,
            &BTreeSet::new(),
            deadline,
        )
        .await;
        assert_eq!(result, BringsResult::not_evaluated(reason::TIMEOUT));
        *surface.cand_index.lock().unwrap() = Err(NodError::config_layer(
            "config.evaluation_failed",
            "ifd disabled",
        ));
        let (result, _) = option_brings_for_system(
            &svc,
            &surface,
            &source("base"),
            &source("cand"),
            &system("alpha"),
            &system("alpha"),
            &env,
            &BTreeSet::new(),
            deadline,
        )
        .await;
        assert_eq!(
            result,
            BringsResult::not_evaluated(reason::DEFINITION_INDEX_UNAVAILABLE)
        );
    }

    #[tokio::test]
    async fn option_brings_budget_overflow_is_unprovable_without_extra_paths() {
        let surface = FakeSurface::new();
        *surface.base_index.lock().unwrap() = Ok(DefinitionIndexObservation {
            entries: Vec::new(),
            scanned: 0,
            skipped_internal: 0,
            truncated: false,
            failed: Vec::new(),
        });
        let entries: Vec<_> = (0..300)
            .map(|index| index_entry(&[&format!("opt{index:03}")], 1, "d"))
            .collect();
        *surface.cand_index.lock().unwrap() = Ok(DefinitionIndexObservation {
            entries,
            scanned: 300,
            skipped_internal: 0,
            truncated: false,
            failed: Vec::new(),
        });
        {
            let mut values = surface.cand_values.lock().unwrap();
            for index in 0..300 {
                values.insert(
                    path(&[&format!("opt{index:03}")]),
                    ValueRepr::json(serde_json::json!(1)),
                );
            }
        }
        let svc = service();
        let env = EvalEnvironment::default();
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let (result, diff) = option_brings_for_system(
            &svc,
            &surface,
            &source("base"),
            &source("cand"),
            &system("alpha"),
            &system("alpha"),
            &env,
            &BTreeSet::new(),
            deadline,
        )
        .await;
        assert_eq!(
            result,
            BringsResult::unprovable(reason::BRINGS_VALUE_BUDGET_EXCEEDED)
        );
        let diff = diff.expect("diff");
        assert_eq!(diff.candidates_total, 300);
        assert_eq!(diff.unclassified, 44);
        assert_eq!(diff.added.len(), 256);
        assert!(diff.truncated);
        // Only the listed 256 paths were fetched in the single side batch.
        assert_eq!(surface.last_value_path_count.load(Ordering::SeqCst), 256);
        assert!(diff
            .added
            .iter()
            .all(|entry| entry.path != path(&["opt299"])));
    }

    #[tokio::test]
    async fn preference_finding_basis_none_and_guards() {
        let surface = FakeSurface::new();
        *surface.repo_index.lock().unwrap() = Ok(RepoOptionIndexObservation {
            entries: vec![RepoOptionIndexEntry {
                path: path(&["feature", "enable"]),
                files: vec!["modules/feature.nix".into()],
                type_name: "bool".into(),
            }],
            truncated: false,
        });
        surface.cand_values.lock().unwrap().insert(
            path(&["feature", "enable"]),
            ValueRepr::json(serde_json::json!(true)),
        );
        surface.base_values.lock().unwrap().insert(
            path(&["feature", "enable"]),
            ValueRepr::json(serde_json::json!(false)),
        );
        let mut observations: BTreeMap<String, TargetObservation> = BTreeMap::new();
        let hand_file = Some("modules/feature.nix".to_string());
        let mut ref_obs = ObservationSummary {
            defined: true,
            value: ValueRepr::json(serde_json::json!(true)),
            definitions: vec![Definition::new(
                hand_file.clone(),
                None,
                Some(100),
                DefinitionOwner::Hand,
                true,
                None,
            )],
            effective_priority: Some(100),
            origin_status: nod_domain::config_layer::OriginStatus::available(false),
        };
        ref_obs.definitions[0].owner = DefinitionOwner::Hand;
        let descriptor = OptionDescriptor {
            type_name: "bool".into(),
            structured: true,
            read_only: false,
            merge_strategy: "nixos".into(),
            destructive: false,
            privileged: false,
            value_paths_allowed: false,
            description: None,
            declared_in: Some(DeclarationOrigin::External),
            declaration_files: Vec::new(),
        };
        observations.insert(
            "ref".into(),
            TargetObservation {
                descriptor: Some(descriptor.clone()),
                observation: Some(ref_obs),
            },
        );
        observations.insert(
            "target".into(),
            TargetObservation {
                descriptor: Some(descriptor),
                observation: Some(ObservationSummary::not_declared("x")),
            },
        );
        let discovered = vec![system("agg"), system("ref"), system("target")];
        let target_systems: BTreeSet<String> = ["target".to_string()].into_iter().collect();
        let svc = service();
        let env = EvalEnvironment::default();
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let finding = preference_from_observations(
            &svc,
            &surface,
            &source("cand"),
            &discovered,
            &target_systems,
            &path(&["upstream", "enable"]),
            &observations,
            &env,
            deadline,
        )
        .await
        .expect("finding");
        assert_eq!(finding.basis, RepoAlternativeBasis::SameFileDeclaration);
        assert_eq!(finding.reference_systems, vec!["ref".to_string()]);
        assert_eq!(
            finding.reference_files,
            vec!["modules/feature.nix".to_string()]
        );
        assert_eq!(finding.candidates.len(), 1);
        assert_eq!(
            finding.candidates[0].value_on_reference,
            serde_json::json!(true)
        );
        assert_eq!(
            finding.candidates[0].value_on_target,
            serde_json::json!(false)
        );

        // Option declared in repo on target -> no finding.
        let mut repo_owned = observations.clone();
        repo_owned
            .get_mut("target")
            .unwrap()
            .descriptor
            .as_mut()
            .unwrap()
            .declared_in = Some(DeclarationOrigin::Repo);
        let none = preference_from_observations(
            &svc,
            &surface,
            &source("cand"),
            &discovered,
            &target_systems,
            &path(&["upstream", "enable"]),
            &repo_owned,
            &env,
            deadline,
        )
        .await;
        assert!(none.is_none());

        // Repo module already active on target (hand repo definition) -> none.
        let mut active = observations.clone();
        let active_obs = active.get_mut("target").unwrap();
        active_obs.observation = Some(ObservationSummary {
            defined: true,
            value: ValueRepr::json(serde_json::json!(true)),
            definitions: vec![Definition::new(
                hand_file,
                None,
                Some(100),
                DefinitionOwner::Hand,
                true,
                None,
            )],
            effective_priority: Some(100),
            origin_status: nod_domain::config_layer::OriginStatus::available(false),
        });
        let none = preference_from_observations(
            &svc,
            &surface,
            &source("cand"),
            &discovered,
            &target_systems,
            &path(&["upstream", "enable"]),
            &active,
            &env,
            deadline,
        )
        .await;
        assert!(none.is_none());

        // Repo-only candidate declared in another repo file -> fallback basis.
        *surface.repo_index.lock().unwrap() = Ok(RepoOptionIndexObservation {
            entries: vec![RepoOptionIndexEntry {
                path: path(&["feature", "enable"]),
                files: vec!["modules/other.nix".into()],
                type_name: "bool".into(),
            }],
            truncated: false,
        });
        let finding = preference_from_observations(
            &svc,
            &surface,
            &source("cand"),
            &discovered,
            &target_systems,
            &path(&["upstream", "enable"]),
            &observations,
            &env,
            deadline,
        )
        .await
        .expect("repo definition only finding");
        assert_eq!(finding.basis, RepoAlternativeBasis::RepoDefinitionOnly);
    }
}
