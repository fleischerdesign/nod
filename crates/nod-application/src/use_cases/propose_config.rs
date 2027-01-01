//! `config_propose` use case: greenfield intent compiler state machine
//! (spec §18 A13/A14/A17/A21).
//!
//! Requested -> L0 static -> Locked -> P -> Admissible -> Written -> Q ->
//! Gate -> Kept | Reverted (-> Refused).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;

use crate::config_layer::{
    bounded_query, build_coverage, ConfigLayerService, LAYOUT_V1_INTENTS_DIR,
    PROPOSE_TOTAL_TIMEOUT_SECS,
};
use crate::contract::ApiError;
use crate::use_cases::check_config::{self, CheckRequest};
use crate::use_cases::config_support::{anchor_coverage_for, ensure_complete};
use nod_domain::config_intent::{
    apply_changes, document_digest, environment_digest, expected_markers, intent_set_digest,
    is_reserved_path, validate_document, write_gate, GateDecision, IndexSummary, IntentChange,
    IntentOp, IntentSet, LoaderSummary, PreviewSummary, ProposalDigest, ProposalDigestInput,
    ProposeChangeReport, ProposeOutcome, ProposeReport, WriteReceipt,
};
use nod_domain::config_layer::{
    reason, BaseViewSummary, CheckDepth, CheckReport, CheckStatus, EvalEnvironment,
    LoaderFileDetection, Observation, ProofLevels, ProofResult, SourceState, SurfaceQuery,
    SystemRef,
};
use nod_domain::config_workspace::{
    committable, invert_commit, EvidenceRecord, EvidenceSummary, EVIDENCE_SCHEMA_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::IntentRepoPort;
use nod_domain::time::now;

/// Request for `config_propose`.
pub struct ProposeRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Domain changes built from the strict DTO.
    pub changes: Vec<IntentChange>,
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
        LoaderFileDetection::Canonical { digest } => LoaderSummary {
            version: Some("1".to_string()),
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
        let (op, path, systems, digest) =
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
                    document.scope.systems.clone(),
                    document_digest(document)?,
                )
            };
        reports.push(ProposeChangeReport {
            id: change.id.clone(),
            op,
            path,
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
    // L0 static: layout, surface, document schema, reserved paths, secrets.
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
    for change in &request.changes {
        if let IntentChange::Upsert(document) = change {
            validate_document(document)?;
            if is_reserved_path(&document.path, &reserved_prefixes) {
                return Err(NodError::config_layer(
                    "config.reserved_path",
                    format!(
                        "path `{}` is reserved by the surface",
                        document.path.display_dotted()
                    ),
                )
                .into());
            }
            if service
                .redaction_rules()
                .value_contains_secret_in_values(document.value.data())
            {
                return Err(NodError::config_layer(
                    "config.secret_value_refused",
                    format!(
                        "intent `{}` value for `{}` looks secret; intents are stored in the world-readable Nix store",
                        document.id,
                        document.path.display_dotted()
                    ),
                )
                .into());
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
                "nod/loader.nix does not match the embedded loader v1 digest (loader_modified)",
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
        LoaderFileDetection::Canonical { .. } | LoaderFileDetection::Unknown => {}
    }
    let before_set = repo_port.read_intents(&pre_source).await?;
    let (changes, undo_of, reverts) = if let Some(undo_commit) = &request.undo {
        if !request.changes.is_empty() {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                "undo is exclusive with changes",
            )
            .into());
        }
        let diff = repo_port
            .commit_intent_diff(&request.repo, undo_commit)
            .await?;
        let inverted = invert_commit(&diff.before, &diff.after, &before_set)?;
        (
            inverted,
            Some(diff.commit.clone()),
            vec![diff.commit.clone()],
        )
    } else {
        (request.changes.clone(), None, Vec::new())
    };
    let applied = apply_changes(&before_set, &changes, &reserved_prefixes)?;
    let loader = loader_summary(&loader_detection);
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
        for change in &changes {
            if let IntentChange::Upsert(document) = change {
                for system in &document.scope.systems {
                    in_scope.insert(system.clone());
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
        return Ok(ProposeReport {
            schema_version: 1,
            outcome: ProposeOutcome::NoChange,
            changes,
            intent_set_digest: intent_set_digest(&applied.set),
            proposal_digest: ProposalDigest::compute(&digest_input),
            loader,
            check: no_change_check_report(service, &surface, &pre_source),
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
        });
    }

    // Resolve in-scope systems and target paths from changes.
    let mut in_scope: BTreeSet<String> = BTreeSet::new();
    let mut target_paths: BTreeSet<nod_domain::config_layer::OptionPath> = BTreeSet::new();
    for change in &changes {
        match change {
            IntentChange::Upsert(document) => {
                for system in &document.scope.systems {
                    in_scope.insert(system.clone());
                }
                target_paths.insert(document.path.clone());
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
                target_paths.insert(old.path.clone());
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

    // P evaluation: discover systems and check admissibility on the base view.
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
    for system in &in_scope_vec {
        if !discovered.contains_key(system) {
            return Err(ApiError::from(NodError::config_layer(
                "config.system_not_found",
                format!("system '{system}' was not discovered"),
            ))
            .with_details(json!({ "system": system })));
        }
    }
    for change in &changes {
        let IntentChange::Upsert(document) = change else {
            continue;
        };
        let reserved = is_reserved_path(&document.path, &reserved_prefixes);
        for system_name in &document.scope.systems {
            let Some(system) = discovered.get(system_name) else {
                return Err(NodError::config_layer(
                    "config.system_not_found",
                    format!("system '{system_name}' was not discovered"),
                )
                .into());
            };
            let query = SurfaceQuery::Admissibility {
                path: document.path.clone(),
                op: document.op,
                value: document.value.data().clone(),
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
                        && observation.collection != nod_domain::config_intent::Collection::List
                    {
                        return Err(NodError::config_layer(
                            "config.op_mismatch",
                            format!(
                                "order is only valid for add on lists (system `{system_name}`)"
                            ),
                        )
                        .into());
                    }
                    let base_priority = observation.base_priority;
                    nod_domain::config_intent::admit(
                        document.op,
                        document.value.data(),
                        &observation,
                        base_priority,
                        reserved,
                    )
                    .map_err(|error| {
                        add_context(
                            error,
                            format!(
                                "system `{system_name}`, path `{}`",
                                document.path.display_dotted()
                            ),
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
    let _post_source = match service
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
    };
    let check = match check_config::execute(&check_service, check_request).await {
        Ok(report) => report,
        Err(error) => {
            return Err(rollback_error(&repo_port, &request.repo, &receipt, error).await);
        }
    };
    let gate = write_gate(&check, &in_scope_vec);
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
    })
}
