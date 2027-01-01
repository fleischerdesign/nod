//! `config_init` and `config_init --verify` use case (CFG-4a B5/B6).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, ConfigLayerService, LAYOUT_V1_INTENTS_DIR, PROPOSE_TOTAL_TIMEOUT_SECS,
};
use crate::contract::ApiError;
use crate::use_cases::config_support::{
    anchor_coverage_for, derivation_diff_for, discover_with_env, ensure_not_frozen,
    loader_summary_from_detection, query_closure, AnchorReport,
};
use nod_domain::config_drv_diff::SystemDerivationDiff;
use nod_domain::config_intent::{GateDecision, IndexSummary};
use nod_domain::config_layer::{
    reason, LoaderFileDetection, Observation, ProofFailure, ProofReason, SourceState, SurfaceQuery,
    SystemRef,
};
use nod_domain::config_workspace::{
    upgrade_equivalence_gate, AnchorGuidance, AnchorState, InitOutcome, InitReport,
    InitSystemReport, NodPath, SystemEquivalence, WorkspaceWrite, CFG4_REPORT_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::{IntentRepoPort, SurfaceAdapterPort};

/// Request for `config_init`.
pub struct InitRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Read-only verify mode (B6).
    pub verify: bool,
    /// Base revision for verify (defaults to HEAD).
    pub base: Option<String>,
    /// Prove and restore instead of keeping the scaffold.
    pub dry_run: bool,
    /// CFG-4b: upgrade canonical loader v1 to v2 (C7).
    pub upgrade: bool,
}

fn validate_layout(service: &ConfigLayerService) -> Result<(), ApiError> {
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
    Ok(())
}

/// Checks the intents directory holds only .gitkeep and intent JSON files
/// (B5 refusal `config.layout_unsupported`).
fn validate_intents_dir(repo: &Path) -> Result<(), ApiError> {
    let dir = repo.join(LAYOUT_V1_INTENTS_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(NodError::config_layer(
                "config.layout_unsupported",
                format!("cannot read `{}`: {error}", dir.display()),
            )
            .into())
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            NodError::config_layer(
                "config.layout_unsupported",
                format!("cannot inspect intents directory: {error}"),
            )
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        let file_type = entry.file_type().map_err(|error| {
            NodError::config_layer(
                "config.layout_unsupported",
                format!("cannot inspect `{name}`: {error}"),
            )
        })?;
        if !file_type.is_file() {
            return Err(NodError::config_layer(
                "config.layout_unsupported",
                format!("non-intent entry `{name}` in nod/intents"),
            )
            .into());
        }
        if name == ".gitkeep" {
            continue;
        }
        let valid_intent = name
            .strip_suffix(".json")
            .is_some_and(|stem| nod_domain::config_intent::IntentId::parse(stem).is_ok());
        if !valid_intent {
            return Err(NodError::config_layer(
                "config.layout_unsupported",
                format!("non-intent entry `{name}` in nod/intents"),
            )
            .into());
        }
    }
    Ok(())
}

fn anchor_state_map(report: &AnchorReport) -> BTreeMap<String, AnchorState> {
    report
        .statuses
        .iter()
        .map(|status| (status.system.clone(), status.state.clone()))
        .collect()
}

fn guidance_for(
    surface: &Arc<dyn SurfaceAdapterPort>,
    systems: &[SystemRef],
) -> Vec<AnchorGuidance> {
    let mut sorted = systems.to_vec();
    sorted.sort_by(|left, right| left.name.cmp(&right.name));
    sorted
        .into_iter()
        .map(|system| AnchorGuidance {
            guidance: surface.anchor_guidance(&system),
            system: system.name,
        })
        .collect()
}

/// Executes `config_init`.
pub async fn execute(
    service: &ConfigLayerService,
    request: InitRequest,
) -> Result<InitReport, ApiError> {
    validate_layout(service)?;
    let surface = service.select_surface(None)?;
    let deadline = Instant::now() + Duration::from_secs(PROPOSE_TOTAL_TIMEOUT_SECS);
    if request.verify {
        return execute_verify(service, &surface, request, deadline).await;
    }
    let repo_port = service.intent_repo().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "no intent repository adapter is bound",
        ))
    })?;
    let _lock = repo_port
        .lock(&request.repo, Duration::from_secs(5))
        .await?;
    validate_intents_dir(&request.repo)?;
    let pre_source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let detection = ensure_not_frozen(&surface, &pre_source)?;
    match &detection {
        LoaderFileDetection::Modified { .. } => {
            return Err(NodError::config_layer(
                "config.loader_unrecognized",
                "nod/loader.nix exists but does not match an embedded canonical loader digest (loader_modified)",
            )
            .into());
        }
        LoaderFileDetection::Unknown => {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "surface cannot detect the loader file",
            )
            .into());
        }
        LoaderFileDetection::Canonical { version, .. } => {
            if request.upgrade {
                if version == "2" {
                    return execute_no_change(
                        service,
                        &surface,
                        &pre_source,
                        &detection,
                        false,
                        deadline,
                    )
                    .await;
                }
                return execute_upgrade(service, &surface, &request, deadline).await;
            }
            return execute_no_change(
                service,
                &surface,
                &pre_source,
                &detection,
                version == "1",
                deadline,
            )
            .await;
        }
        LoaderFileDetection::Missing if request.upgrade => {
            return Err(NodError::config_layer(
                "config.anchor_missing",
                "config init --upgrade requires an existing canonical loader v1",
            )
            .into());
        }
        LoaderFileDetection::Missing | LoaderFileDetection::Frozen { .. } => {}
    }
    let canonical = surface.canonical_loader_bytes().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "surface does not provide canonical loader v2 bytes",
        ))
    })?;
    let mut writes = Vec::new();
    writes.push(WorkspaceWrite::write(
        NodPath::loader(),
        canonical.as_bytes().to_vec(),
    ));
    let gitkeep_path = request.repo.join("nod/intents/.gitkeep");
    match std::fs::symlink_metadata(&gitkeep_path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(NodError::config_layer(
                "config.layout_unsupported",
                "nod/intents/.gitkeep is not a regular file",
            )
            .into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            writes.push(WorkspaceWrite::write(NodPath::gitkeep(), Vec::new()));
        }
        Err(error) => {
            return Err(NodError::config_layer(
                "config.write_failed",
                format!("cannot inspect nod/intents/.gitkeep: {error}"),
            )
            .into())
        }
    }
    let preflight_paths: Vec<String> = writes
        .iter()
        .map(|write| write.path.as_str().to_string())
        .collect();
    repo_port.preflight(&request.repo, &preflight_paths).await?;
    let fingerprint_before = repo_port
        .status_fingerprint(&request.repo, &preflight_paths)
        .await?;
    let receipt = repo_port.write_paths(&request.repo, &writes).await?;
    let post_source = match service
        .source_fetch
        .working_tree_source(&request.repo)
        .await
    {
        Ok(source) => source,
        Err(error) => {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(error.into());
        }
    };
    let (env, systems) = match discover_with_env(service, &surface, &post_source, deadline).await {
        Ok(result) => result,
        Err(error) => {
            return Err(restore_error(&repo_port, &request.repo, &receipt, error).await);
        }
    };
    let anchor_report = match anchor_coverage_for(
        service,
        &surface,
        &post_source,
        &systems,
        &env,
        deadline,
    )
    .await
    {
        Ok(report) => report,
        Err(error) => {
            return Err(restore_error(&repo_port, &request.repo, &receipt, error).await);
        }
    };
    let anchor_states = anchor_state_map(&anchor_report);
    let mut blocking: Vec<ProofFailure> = Vec::new();
    let mut report_warnings: Vec<ProofReason> = Vec::new();
    let mut system_reports: Vec<InitSystemReport> = Vec::new();
    let post_detection = surface.loader_file_detection(&post_source);
    let mut level0_failures = Vec::new();
    if !matches!(
        &post_detection,
        LoaderFileDetection::Canonical { version, .. } if version == "2"
    ) {
        level0_failures.push(ProofFailure {
            code: "loader_unrecognized".to_string(),
            detail: "canonical loader v2 is not present on Q".to_string(),
            system: None,
            path: None,
        });
    }
    blocking.extend(level0_failures.clone());
    for system in &systems {
        let mut system_failures = Vec::new();
        let mut system_warnings = Vec::new();
        let before = query_closure(
            surface.as_ref(),
            &pre_source,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await
        .ok();
        let after = query_closure(
            surface.as_ref(),
            &post_source,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let (base_drv, before_assertions) = match &before {
            Some(observation) if !observation.evaluation_failed => (
                observation.drv_path.clone(),
                observation.failed_assertions.clone(),
            ),
            _ => (None, Vec::new()),
        };
        let (after_drv, after_assertions, after_ok) = match &after {
            Ok(observation) => (
                observation.drv_path.clone(),
                observation.failed_assertions.clone(),
                !observation.evaluation_failed && observation.drv_path.is_some(),
            ),
            Err(_) => (None, Vec::new(), false),
        };
        if !after_ok {
            system_failures.push(ProofFailure {
                code: reason::CLOSURE_EVALUATION_FAILED.to_string(),
                detail: "toplevel closure did not evaluate at Q".to_string(),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        let new_failed: Vec<String> = after_assertions
            .iter()
            .filter(|assertion| !before_assertions.contains(assertion))
            .cloned()
            .collect();
        for assertion in &new_failed {
            system_failures.push(ProofFailure {
                code: reason::ASSERTION_FAILED.to_string(),
                detail: assertion.clone(),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        let source_coupling =
            matches!((&base_drv, &after_drv), (Some(before), Some(after)) if before != after);
        if source_coupling {
            let warning = ProofReason::with_detail(
                reason::SOURCE_COUPLING,
                format!(
                    "system `{}`: P drvPath {} differs from Q drvPath {} (files unreferenced without anchor)",
                    system.name,
                    base_drv.as_deref().unwrap_or("-"),
                    after_drv.as_deref().unwrap_or("-")
                ),
            );
            system_warnings.push(warning.clone());
            report_warnings.push(warning);
        }
        blocking.extend(system_failures.clone());
        system_reports.push(InitSystemReport {
            system: system.name.clone(),
            anchor: anchor_states
                .get(&system.name)
                .cloned()
                .unwrap_or(AnchorState::Missing),
            base_drv_path: base_drv,
            candidate_drv_path: after_drv,
            control_drv_path: None,
            marker_candidate: None,
            marker_control: None,
            failed_assertions: after_assertions,
            new_failed_assertions: new_failed,
            inert: false,
            source_coupling,
            failures: system_failures,
            warnings: system_warnings,
        });
    }
    system_reports.sort_by(|left, right| left.system.cmp(&right.system));
    let gate = GateDecision {
        required: vec!["schema_syntax".to_string(), "full_systems".to_string()],
        satisfied: blocking.is_empty(),
        blocking: blocking.clone(),
    };
    let fingerprint_after = match repo_port
        .status_fingerprint(&request.repo, &preflight_paths)
        .await
    {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            return Err(restore_error(&repo_port, &request.repo, &receipt, error.into()).await)
        }
    };
    if fingerprint_after != fingerprint_before {
        return Err(restore_error(
            &repo_port,
            &request.repo,
            &receipt,
            NodError::config_layer(
                "config.concurrent_modification",
                "workspace changed concurrently outside the touched nod paths",
            )
            .into(),
        )
        .await);
    }
    let outcome = if gate.satisfied {
        if request.dry_run {
            restore_receipt(&repo_port, &request.repo, &receipt).await?;
            InitOutcome::DryRun
        } else {
            InitOutcome::Kept
        }
    } else {
        restore_receipt(&repo_port, &request.repo, &receipt).await?;
        InitOutcome::Reverted
    };
    Ok(InitReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        verify: false,
        outcome,
        loader: loader_summary_from_detection(&post_detection),
        coverage: anchor_report.coverage,
        anchors: anchor_report.statuses.clone(),
        systems: system_reports,
        gate,
        guidance: guidance_for(&surface, &systems),
        warnings: report_warnings,
        index: IndexSummary {
            staged: outcome == InitOutcome::Kept,
            restored: matches!(outcome, InitOutcome::DryRun | InitOutcome::Reverted),
        },
    })
}

async fn execute_no_change(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    pre_source: &SourceState,
    detection: &LoaderFileDetection,
    upgrade_hint: bool,
    deadline: Instant,
) -> Result<InitReport, ApiError> {
    let (env, systems) = discover_with_env(service, surface, pre_source, deadline).await?;
    let anchor_report =
        anchor_coverage_for(service, surface, pre_source, &systems, &env, deadline).await?;
    let anchor_states = anchor_state_map(&anchor_report);
    let mut system_reports = Vec::new();
    for system in &systems {
        system_reports.push(InitSystemReport {
            system: system.name.clone(),
            anchor: anchor_states
                .get(&system.name)
                .cloned()
                .unwrap_or(AnchorState::Missing),
            base_drv_path: None,
            candidate_drv_path: None,
            control_drv_path: None,
            marker_candidate: None,
            marker_control: None,
            failed_assertions: Vec::new(),
            new_failed_assertions: Vec::new(),
            inert: false,
            source_coupling: false,
            failures: Vec::new(),
            warnings: Vec::new(),
        });
    }
    system_reports.sort_by(|left, right| left.system.cmp(&right.system));
    let warnings = if upgrade_hint {
        vec![ProofReason::new(reason::LOADER_UPGRADE_AVAILABLE)]
    } else {
        Vec::new()
    };
    Ok(InitReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        verify: false,
        outcome: InitOutcome::NoChange,
        loader: loader_summary_from_detection(detection),
        coverage: anchor_report.coverage,
        anchors: anchor_report.statuses,
        systems: system_reports,
        gate: GateDecision {
            required: Vec::new(),
            satisfied: true,
            blocking: Vec::new(),
        },
        guidance: guidance_for(surface, &systems),
        warnings,
        index: IndexSummary {
            staged: false,
            restored: false,
        },
    })
}

async fn execute_upgrade(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    request: &InitRequest,
    deadline: Instant,
) -> Result<InitReport, ApiError> {
    let repo_port = service.intent_repo().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "no intent repository adapter is bound",
        ))
    })?;
    let pre_source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let detection = ensure_not_frozen(surface, &pre_source)?;
    let version = match &detection {
        LoaderFileDetection::Canonical { version, .. } => version.clone(),
        LoaderFileDetection::Modified { .. } => {
            return Err(NodError::config_layer(
                "config.loader_unrecognized",
                "nod/loader.nix exists but does not match an embedded canonical loader digest (loader_modified)",
            )
            .into())
        }
        LoaderFileDetection::Unknown => {
            return Err(NodError::config_layer(
                "config.repository_unsupported",
                "surface cannot detect the loader file",
            )
            .into())
        }
        LoaderFileDetection::Missing => {
            return Err(NodError::config_layer(
                "config.anchor_missing",
                "config init --upgrade requires an existing canonical loader v1",
            )
            .into())
        }
        LoaderFileDetection::Frozen { .. } => unreachable!("frozen checked above"),
    };
    if version == "2" {
        return execute_no_change(service, surface, &pre_source, &detection, false, deadline).await;
    }
    let canonical = surface
        .canonical_loader_bytes_for("2")
        .or_else(|| surface.canonical_loader_bytes())
        .ok_or_else(|| {
            ApiError::from(NodError::config_layer(
                "config.repository_unsupported",
                "surface does not provide canonical loader v2 bytes",
            ))
        })?;
    let write_path = nod_domain::config_workspace::NodPath::loader();
    let preflight_paths = vec![write_path.as_str().to_string()];
    repo_port.preflight(&request.repo, &preflight_paths).await?;
    let fingerprint_before = repo_port
        .status_fingerprint(&request.repo, &preflight_paths)
        .await?;
    let writes = vec![WorkspaceWrite::write(
        write_path,
        canonical.as_bytes().to_vec(),
    )];
    let receipt = repo_port.write_paths(&request.repo, &writes).await?;
    let post_source = match service
        .source_fetch
        .working_tree_source(&request.repo)
        .await
    {
        Ok(source) => source,
        Err(error) => {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(error.into());
        }
    };
    let (env, systems) = match discover_with_env(service, surface, &post_source, deadline).await {
        Ok(result) => result,
        Err(error) => return Err(restore_error(&repo_port, &request.repo, &receipt, error).await),
    };
    let anchor_report =
        match anchor_coverage_for(service, surface, &post_source, &systems, &env, deadline).await {
            Ok(report) => report,
            Err(error) => {
                return Err(restore_error(&repo_port, &request.repo, &receipt, error).await)
            }
        };
    let anchor_states = anchor_state_map(&anchor_report);
    let mut equivalences = Vec::new();
    let mut system_reports = Vec::new();
    let mut blocking = Vec::new();
    let mut report_warnings = Vec::new();
    let post_detection = surface.loader_file_detection(&post_source);
    if !matches!(
        &post_detection,
        LoaderFileDetection::Canonical { version, .. } if version == "2"
    ) {
        blocking.push(ProofFailure {
            code: "loader_unrecognized".to_string(),
            detail: "canonical loader v2 is not present on Q".to_string(),
            system: None,
            path: None,
        });
    }
    for system in &systems {
        let before = query_closure(
            surface.as_ref(),
            &pre_source,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await
        .ok()
        .filter(|observation| !observation.evaluation_failed);
        let after = query_closure(
            surface.as_ref(),
            &post_source,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await
        .ok()
        .filter(|observation| !observation.evaluation_failed);
        let before_failed = before
            .as_ref()
            .map(|observation| observation.failed_assertions.clone())
            .unwrap_or_default();
        let after_failed = after
            .as_ref()
            .map(|observation| observation.failed_assertions.clone())
            .unwrap_or_default();
        let had_intents = repo_port
            .read_intents(&pre_source)
            .await
            .map(|set| !set.expected_markers(&system.name).is_empty())
            .unwrap_or(false);
        let before_drv = before.as_ref().and_then(|obs| obs.drv_path.clone());
        let after_drv = after.as_ref().and_then(|obs| obs.drv_path.clone());
        let derivation_diff = if before_drv.is_some() && before_drv != after_drv {
            Some(
                derivation_diff_for(
                    service,
                    before_drv.as_deref(),
                    after_drv.as_deref(),
                    Some(&pre_source),
                    Some(&post_source),
                    deadline,
                    service.limits.closure_timeout_secs,
                )
                .await,
            )
        } else {
            None
        };
        let equivalence = SystemEquivalence {
            system: system.name.clone(),
            before_drv_path: before_drv,
            after_drv_path: after_drv,
            before_failed_assertions: before_failed.clone(),
            after_failed_assertions: after_failed.clone(),
            had_intents,
            derivation_diff,
        };
        if before_failed != after_failed {
            blocking.push(ProofFailure {
                code: reason::UPGRADE_DRV_MISMATCH.to_string(),
                detail: format!(
                    "system `{}`: failed assertions before={:?} after={:?}",
                    system.name, before_failed, after_failed
                ),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        let source_coupling = equivalence.before_drv_path.is_some()
            && equivalence.before_drv_path != equivalence.after_drv_path;
        let source_coupling_accepted = matches!(
            equivalence.derivation_diff,
            Some(SystemDerivationDiff::SourceCouplingOnly)
        );
        if source_coupling {
            let warning = ProofReason::with_detail(
                if source_coupling_accepted {
                    reason::SOURCE_COUPLING_ATTRIBUTED
                } else {
                    reason::SOURCE_COUPLING_SUSPECTED
                },
                format!("system `{}` changed during loader upgrade", system.name),
            );
            system_reports.push(InitSystemReport {
                system: system.name.clone(),
                anchor: anchor_states
                    .get(&system.name)
                    .cloned()
                    .unwrap_or(AnchorState::Missing),
                base_drv_path: equivalence.before_drv_path.clone(),
                candidate_drv_path: equivalence.after_drv_path.clone(),
                control_drv_path: None,
                marker_candidate: None,
                marker_control: None,
                failed_assertions: after_failed.clone(),
                new_failed_assertions: after_failed
                    .iter()
                    .filter(|assertion| !before_failed.contains(assertion))
                    .cloned()
                    .collect(),
                inert: false,
                source_coupling,
                failures: blocking
                    .iter()
                    .filter(|failure| failure.system.as_deref() == Some(system.name.as_str()))
                    .cloned()
                    .collect(),
                warnings: vec![warning.clone()],
            });
            report_warnings.push(warning);
        } else {
            system_reports.push(InitSystemReport {
                system: system.name.clone(),
                anchor: anchor_states
                    .get(&system.name)
                    .cloned()
                    .unwrap_or(AnchorState::Missing),
                base_drv_path: equivalence.before_drv_path.clone(),
                candidate_drv_path: equivalence.after_drv_path.clone(),
                control_drv_path: None,
                marker_candidate: None,
                marker_control: None,
                failed_assertions: after_failed.clone(),
                new_failed_assertions: after_failed
                    .iter()
                    .filter(|assertion| !before_failed.contains(assertion))
                    .cloned()
                    .collect(),
                inert: false,
                source_coupling: false,
                failures: blocking
                    .iter()
                    .filter(|failure| failure.system.as_deref() == Some(system.name.as_str()))
                    .cloned()
                    .collect(),
                warnings: Vec::new(),
            });
        }
        equivalences.push(equivalence);
    }
    system_reports.sort_by(|left, right| left.system.cmp(&right.system));
    let gate = if blocking.is_empty() {
        upgrade_equivalence_gate(&equivalences)
    } else {
        GateDecision {
            required: vec![
                "schema_syntax".to_string(),
                "full_systems".to_string(),
                "upgrade_equivalence".to_string(),
            ],
            satisfied: false,
            blocking: blocking.clone(),
        }
    };
    let fingerprint_after = match repo_port
        .status_fingerprint(&request.repo, &preflight_paths)
        .await
    {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            return Err(restore_error(&repo_port, &request.repo, &receipt, error.into()).await)
        }
    };
    if fingerprint_after != fingerprint_before {
        return Err(restore_error(
            &repo_port,
            &request.repo,
            &receipt,
            NodError::config_layer(
                "config.concurrent_modification",
                "workspace changed concurrently outside the touched nod paths",
            )
            .into(),
        )
        .await);
    }
    let outcome = if gate.satisfied {
        if request.dry_run {
            restore_receipt(&repo_port, &request.repo, &receipt).await?;
            InitOutcome::DryRun
        } else {
            InitOutcome::Kept
        }
    } else {
        restore_receipt(&repo_port, &request.repo, &receipt).await?;
        InitOutcome::Reverted
    };
    Ok(InitReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        verify: false,
        outcome,
        loader: loader_summary_from_detection(&post_detection),
        coverage: anchor_report.coverage,
        anchors: anchor_report.statuses,
        systems: system_reports,
        gate,
        guidance: guidance_for(surface, &systems),
        warnings: report_warnings,
        index: IndexSummary {
            staged: outcome == InitOutcome::Kept,
            restored: matches!(outcome, InitOutcome::DryRun | InitOutcome::Reverted),
        },
    })
}

async fn execute_verify(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    request: InitRequest,
    deadline: Instant,
) -> Result<InitReport, ApiError> {
    let base_input = request
        .base
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "HEAD".to_string());
    let base_state = service
        .source_fetch
        .source_at_revision(&request.repo, &base_input)
        .await?;
    let candidate_source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let detection = surface.loader_file_detection(&candidate_source);
    let (env, systems) = discover_with_env(service, surface, &candidate_source, deadline).await?;
    let anchor_report = anchor_coverage_for(
        service,
        surface,
        &candidate_source,
        &systems,
        &env,
        deadline,
    )
    .await?;
    let anchor_states = anchor_state_map(&anchor_report);
    let mut blocking: Vec<ProofFailure> = Vec::new();
    let mut report_warnings: Vec<ProofReason> = Vec::new();
    let mut system_reports: Vec<InitSystemReport> = Vec::new();
    for system in &systems {
        let state = anchor_states
            .get(&system.name)
            .cloned()
            .unwrap_or(AnchorState::Missing);
        let mut failures = Vec::new();
        let mut warnings = Vec::new();
        if state != AnchorState::Anchored {
            failures.push(ProofFailure {
                code: reason::ANCHOR_MISSING_ON_SYSTEM.to_string(),
                detail: format!("system `{}` anchor state is {}", system.name, state.token()),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        let marker_candidate = bounded_query(
            surface.query(
                &candidate_source,
                system,
                &SurfaceQuery::Marker,
                &env,
                false,
            ),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await;
        let marker_control = bounded_query(
            surface.query_base_view(
                &candidate_source,
                system,
                &SurfaceQuery::Marker,
                &env,
                false,
            ),
            deadline,
            service.limits.query_timeout_secs,
        )
        .await;
        let marker_ids = |result: &Result<Observation, NodError>| -> Option<Vec<String>> {
            match result {
                Ok(Observation::Marker(marker)) if marker.present => Some(marker.ids.clone()),
                _ => None,
            }
        };
        let candidate_ids = marker_ids(&marker_candidate);
        let control_ids = marker_ids(&marker_control);
        if candidate_ids.as_deref() != Some(&[][..]) {
            failures.push(ProofFailure {
                code: reason::MARKER_MISMATCH.to_string(),
                detail: format!(
                    "candidate marker must be [] on `{}`, got {:?}",
                    system.name, candidate_ids
                ),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        if control_ids.as_deref() != Some(&[][..]) {
            failures.push(ProofFailure {
                code: reason::MARKER_MISMATCH.to_string(),
                detail: format!(
                    "base-view marker must be [] on `{}`, got {:?}",
                    system.name, control_ids
                ),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        let candidate_closure = query_closure(
            surface.as_ref(),
            &candidate_source,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let control_closure = query_closure(
            surface.as_ref(),
            &candidate_source,
            system,
            &env,
            true,
            false,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let base_closure = query_closure(
            surface.as_ref(),
            &base_state,
            system,
            &env,
            false,
            true,
            deadline,
            service.limits.closure_timeout_secs,
        )
        .await;
        let (candidate_drv, failed_assertions, candidate_ok) = match &candidate_closure {
            Ok(observation) => (
                observation.drv_path.clone(),
                observation.failed_assertions.clone(),
                !observation.evaluation_failed && observation.drv_path.is_some(),
            ),
            Err(_) => (None, Vec::new(), false),
        };
        if !candidate_ok {
            failures.push(ProofFailure {
                code: reason::CLOSURE_EVALUATION_FAILED.to_string(),
                detail: "candidate toplevel closure did not evaluate".to_string(),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        for assertion in &failed_assertions {
            failures.push(ProofFailure {
                code: reason::ASSERTION_FAILED.to_string(),
                detail: assertion.clone(),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        let control_drv = match &control_closure {
            Ok(observation) if !observation.evaluation_failed => observation.drv_path.clone(),
            Ok(_) => None,
            Err(_) => {
                failures.push(ProofFailure {
                    code: reason::CLOSURE_EVALUATION_FAILED.to_string(),
                    detail: "base-view control toplevel closure did not evaluate".to_string(),
                    system: Some(system.name.clone()),
                    path: None,
                });
                None
            }
        };
        let mut inert = state == AnchorState::Anchored
            && candidate_ids.as_deref() == Some(&[][..])
            && control_ids.as_deref() == Some(&[][..])
            && candidate_ok
            && matches!((&candidate_drv, &control_drv), (Some(left), Some(right)) if left == right);
        if matches!((&candidate_drv, &control_drv), (Some(left), Some(right)) if left != right) {
            failures.push(ProofFailure {
                code: reason::ANCHOR_EDIT_CHANGED_CLOSURE.to_string(),
                detail: format!(
                    "system `{}`: candidate drvPath {} differs from base-view control drvPath {}",
                    system.name,
                    candidate_drv.as_deref().unwrap_or("-"),
                    control_drv.as_deref().unwrap_or("-")
                ),
                system: Some(system.name.clone()),
                path: None,
            });
            inert = false;
        }
        let (base_drv, base_assertions) = match &base_closure {
            Ok(observation) if !observation.evaluation_failed => (
                observation.drv_path.clone(),
                observation.failed_assertions.clone(),
            ),
            _ => (None, Vec::new()),
        };
        let new_failed: Vec<String> = failed_assertions
            .iter()
            .filter(|assertion| !base_assertions.contains(assertion))
            .cloned()
            .collect();
        let source_coupling =
            matches!((&base_drv, &candidate_drv), (Some(before), Some(after)) if before != after);
        if source_coupling {
            let diff = derivation_diff_for(
                service,
                base_drv.as_deref(),
                candidate_drv.as_deref(),
                Some(&base_state),
                Some(&candidate_source),
                deadline,
                service.limits.closure_timeout_secs,
            )
            .await;
            let (code, classification) = match &diff {
                SystemDerivationDiff::SourceCouplingOnly => (
                    reason::SOURCE_COUPLING_ATTRIBUTED,
                    "source coupling (source-path only)",
                ),
                SystemDerivationDiff::Changed { .. } => {
                    (reason::HAND_CHANGE, "plumbing (derivation content change)")
                }
                SystemDerivationDiff::Unprovable { reason: reason_obj } => (
                    reason::ANCHOR_EDIT_CHANGED_CLOSURE,
                    match reason_obj.code.as_str() {
                        reason::DERIVATION_UNAVAILABLE => {
                            "closure change attribution unprovable (derivation_unavailable)"
                        }
                        reason::DERIVATION_DIFF_BOUND_EXCEEDED => {
                            "closure change attribution unprovable (derivation_diff_bound_exceeded)"
                        }
                        _ => "closure change attribution unprovable",
                    },
                ),
                SystemDerivationDiff::Equal => (
                    reason::ANCHOR_EDIT_CHANGED_CLOSURE,
                    "closure change attribution unavailable",
                ),
            };
            let warning = ProofReason::with_detail(
                code,
                format!(
                    "system `{}`: base drvPath {} differs from candidate drvPath {} ({classification})",
                    system.name,
                    base_drv.as_deref().unwrap_or("-"),
                    candidate_drv.as_deref().unwrap_or("-")
                ),
            );
            warnings.push(warning.clone());
            report_warnings.push(warning);
        }
        if !inert && failures.is_empty() {
            failures.push(ProofFailure {
                code: reason::ANCHOR_MISSING_ON_SYSTEM.to_string(),
                detail: format!("inert anchor proof failed on `{}`", system.name),
                system: Some(system.name.clone()),
                path: None,
            });
        }
        blocking.extend(failures.clone());
        system_reports.push(InitSystemReport {
            system: system.name.clone(),
            anchor: state,
            base_drv_path: base_drv,
            candidate_drv_path: candidate_drv,
            control_drv_path: control_drv,
            marker_candidate: candidate_ids,
            marker_control: control_ids,
            failed_assertions,
            new_failed_assertions: new_failed,
            inert,
            source_coupling,
            failures,
            warnings,
        });
    }
    system_reports.sort_by(|left, right| left.system.cmp(&right.system));
    let gate = GateDecision {
        required: vec!["anchor_coverage".to_string(), "inert".to_string()],
        satisfied: blocking.is_empty(),
        blocking,
    };
    let outcome = if gate.satisfied {
        InitOutcome::Verified
    } else {
        InitOutcome::Failed
    };
    Ok(InitReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        verify: true,
        outcome,
        loader: loader_summary_from_detection(&detection),
        coverage: anchor_report.coverage,
        anchors: anchor_report.statuses,
        systems: system_reports,
        gate,
        guidance: guidance_for(surface, &systems),
        warnings: report_warnings,
        index: IndexSummary {
            staged: false,
            restored: false,
        },
    })
}

async fn restore_receipt(
    repo_port: &Arc<dyn IntentRepoPort>,
    repo: &Path,
    receipt: &nod_domain::config_intent::WriteReceipt,
) -> Result<(), ApiError> {
    let report = repo_port.restore(repo, receipt).await?;
    if let Some(error) = report.into_failure_error() {
        return Err(error.into());
    }
    Ok(())
}

async fn restore_error(
    repo_port: &Arc<dyn IntentRepoPort>,
    repo: &Path,
    receipt: &nod_domain::config_intent::WriteReceipt,
    error: ApiError,
) -> ApiError {
    match restore_receipt(repo_port, repo, receipt).await {
        Ok(()) => error,
        Err(restore) => restore,
    }
}
