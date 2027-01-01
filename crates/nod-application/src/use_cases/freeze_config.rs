//! `config_freeze` use case (CFG-4a B12/B14).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::config_layer::{ConfigLayerService, LAYOUT_V1_INTENTS_DIR, PROPOSE_TOTAL_TIMEOUT_SECS};
use crate::contract::ApiError;
use crate::use_cases::config_support::{
    anchor_coverage_for, derivation_diff_for, discover_with_env, ensure_complete,
    ensure_not_frozen, loader_summary_from_detection, query_closure, sha256_hex, system_names,
};
use nod_domain::config_intent::{intent_set_digest, IndexSummary, ProposeOutcome};
use nod_domain::config_layer::LoaderFileDetection;
use nod_domain::config_workspace::{
    equivalence_gate as guard_equivalence_gate, FreezeReport, FreezeSystemReport, NodPath,
    SystemEquivalence, WorkspaceWrite, CFG4_REPORT_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::IntentRepoPort;

/// Request for `config_freeze`.
pub struct FreezeRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Human reason (1..500 bytes).
    pub reason: String,
    /// Prove and restore instead of keeping the frozen module.
    pub dry_run: bool,
}

/// Executes `config_freeze`.
pub async fn execute(
    service: &ConfigLayerService,
    request: FreezeRequest,
) -> Result<FreezeReport, ApiError> {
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
    let detection = ensure_not_frozen(&surface, &pre_source)?;
    if matches!(detection, LoaderFileDetection::Modified { .. }) {
        return Err(NodError::config_layer(
            "config.loader_unrecognized",
            "nod/loader.nix exists but does not match canonical loader v1 (loader_modified)",
        )
        .into());
    }
    let intent_set = repo_port.read_intents(&pre_source).await?;
    let (env, systems) = discover_with_env(service, &surface, &pre_source, deadline).await?;
    let anchor_report =
        anchor_coverage_for(service, &surface, &pre_source, &systems, &env, deadline).await?;
    ensure_complete(&anchor_report)?;
    let names = system_names(&systems);
    let frozen = surface.render_frozen(&intent_set, &names);
    if frozen.is_empty() {
        return Err(NodError::config_layer(
            "config.repository_unsupported",
            "surface does not support frozen module rendering",
        )
        .into());
    }
    let frozen_bytes = frozen.into_bytes();
    let frozen_digest = sha256_hex(&frozen_bytes);
    let mut writes: Vec<WorkspaceWrite> = Vec::new();
    writes.push(WorkspaceWrite::write(
        NodPath::loader(),
        frozen_bytes.clone(),
    ));
    for id in intent_set.documents.keys() {
        writes.push(WorkspaceWrite::delete(NodPath::intent(id)));
    }
    writes.push(WorkspaceWrite::delete(NodPath::gitkeep()));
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
            return Err(restore_error(&repo_port, &request.repo, &receipt, error.into()).await)
        }
    };
    let mut equivalences = Vec::with_capacity(systems.len());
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
        equivalences.push(SystemEquivalence {
            system: system.name.clone(),
            before_drv_path: before_drv,
            after_drv_path: after_drv,
            before_failed_assertions: before
                .as_ref()
                .map(|obs| obs.failed_assertions.clone())
                .unwrap_or_default(),
            after_failed_assertions: after
                .as_ref()
                .map(|obs| obs.failed_assertions.clone())
                .unwrap_or_default(),
            had_intents: !intent_set.expected_markers(&system.name).is_empty(),
            derivation_diff,
        });
    }
    let gate = guard_equivalence_gate(&equivalences);
    let post_detection = surface.loader_file_detection(&post_source);
    let loader_summary = match &post_detection {
        LoaderFileDetection::Frozen { .. } => loader_summary_from_detection(&post_detection),
        _ => nod_domain::config_intent::LoaderSummary {
            version: None,
            digest: Some(frozen_digest.clone()),
        },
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
            ProposeOutcome::DryRun
        } else {
            ProposeOutcome::Kept
        }
    } else {
        restore_receipt(&repo_port, &request.repo, &receipt).await?;
        ProposeOutcome::Reverted
    };
    let touched_paths = receipt.staged.clone();
    let systems_report = equivalences
        .iter()
        .map(|entry| FreezeSystemReport {
            system: entry.system.clone(),
            had_intents: entry.had_intents,
            before_drv_path: entry.before_drv_path.clone(),
            after_drv_path: entry.after_drv_path.clone(),
            before_failed_assertions: entry.before_failed_assertions.clone(),
            after_failed_assertions: entry.after_failed_assertions.clone(),
        })
        .collect();
    Ok(FreezeReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        outcome,
        reason: request.reason,
        loader: loader_summary,
        frozen_digest: Some(frozen_digest),
        intent_set_digest: intent_set_digest(&intent_set),
        systems: systems_report,
        gate,
        touched_paths,
        index: IndexSummary {
            staged: outcome == ProposeOutcome::Kept,
            restored: matches!(outcome, ProposeOutcome::DryRun | ProposeOutcome::Reverted),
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
