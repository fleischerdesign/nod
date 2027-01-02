//! `config_commit` use case (CFG-4a B8/B9/B10, evidence commit and reprove).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::config_layer::{ConfigLayerService, LAYOUT_V1_INTENTS_DIR, PROPOSE_TOTAL_TIMEOUT_SECS};
use crate::contract::ApiError;
use crate::use_cases::check_config::{self, CheckRequest};
use crate::use_cases::config_support::{
    anchor_coverage_for, discover_with_env, ensure_complete, ensure_not_frozen,
    loader_summary_from_detection, system_names,
};
use nod_domain::config_intent::{
    canonical_bytes, environment_digest, expected_markers, intent_set_digest, validate_document,
    IntentId, ProposalDigest, ProposalDigestInput,
};
use nod_domain::config_layer::{CheckDepth, LoaderFileDetection, SourceState};
use nod_domain::config_workspace::{
    BranchName, CommitMessage, CommitReceipt, CommitSpec, CommitTarget, EvidenceRecord, NodPath,
    WorkspaceWrite, CFG4_REPORT_SCHEMA_VERSION, MAX_COMMIT_SUBJECT_CHARS, TRAILER_ACTOR,
    TRAILER_INTENT_SET_DIGEST, TRAILER_OPERATION, TRAILER_PATCH_DIGEST, TRAILER_PROPOSAL_DIGEST,
    TRAILER_REVERTS,
};
use nod_domain::errors::NodError;
use nod_domain::ports::config_layer::{EvidenceStorePort, IntentRepoPort, SurfaceAdapterPort};

/// Request for `config_commit`.
pub struct CommitRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Proposal digest to commit (latest evidence when omitted).
    pub proposal_digest: Option<String>,
    /// Optional branch target: `Some("")` uses `nod/<12 hex digest>`;
    /// `None` commits to the current branch.
    pub branch: Option<String>,
    /// Optional subject (≤72 characters).
    pub message: Option<String>,
    /// Re-prove the working tree when no evidence record exists.
    pub reprove: bool,
    /// Actor label for the commit message trailer (reprove only).
    pub actor: String,
}

fn default_subject(operation: &str, touched_count: usize) -> String {
    let plural = if touched_count == 1 { "" } else { "s" };
    let subject = format!("nod config: {operation} ({touched_count} file{plural})");
    subject.chars().take(MAX_COMMIT_SUBJECT_CHARS).collect()
}

fn resolve_target(
    branch: &Option<String>,
    proposal_digest: &str,
) -> Result<CommitTarget, ApiError> {
    match branch {
        None => Ok(CommitTarget::CurrentBranch),
        Some(raw) if raw.trim().is_empty() => {
            let prefix: String = proposal_digest.chars().take(12).collect();
            let name = BranchName::parse(&format!("nod/{prefix}"))?;
            Ok(CommitTarget::NewBranch(name))
        }
        Some(raw) => Ok(CommitTarget::NewBranch(BranchName::parse(raw)?)),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_message(
    service: &ConfigLayerService,
    request: &CommitRequest,
    operation: &str,
    reason: &str,
    proposal_digest: &str,
    intent_set_digest: &str,
    actor: &str,
    reverts: &[String],
    patch_digest: Option<&str>,
    touched_count: usize,
    target: &CommitTarget,
) -> Result<CommitMessage, ApiError> {
    let subject = request
        .message
        .clone()
        .unwrap_or_else(|| default_subject(operation, touched_count));
    let mut trailers = vec![
        (
            TRAILER_PROPOSAL_DIGEST.to_string(),
            proposal_digest.to_string(),
        ),
        (
            TRAILER_INTENT_SET_DIGEST.to_string(),
            intent_set_digest.to_string(),
        ),
        (TRAILER_OPERATION.to_string(), operation.to_string()),
        (TRAILER_ACTOR.to_string(), actor.to_string()),
    ];
    if let Some(digest) = patch_digest {
        trailers.push((TRAILER_PATCH_DIGEST.to_string(), digest.to_string()));
    }
    if !reverts.is_empty() {
        trailers.push((TRAILER_REVERTS.to_string(), reverts.join(",")));
    }
    let message = CommitMessage::build(&subject, reason, trailers)?;
    let rendered = message.render();
    let (_, message_secret) = service.redaction_rules().redact_text(&rendered);
    if message_secret {
        return Err(NodError::config_layer(
            "config.secret_value_refused",
            "commit message looks secret; secret values are never committed",
        )
        .into());
    }
    if let CommitTarget::NewBranch(branch) = target {
        if service
            .redaction_rules()
            .string_looks_secret(branch.as_str())
        {
            return Err(NodError::config_layer(
                "config.secret_value_refused",
                "branch name looks secret; secret values are never committed",
            )
            .into());
        }
    }
    Ok(message)
}

/// Executes `config_commit`.
pub async fn execute(
    service: &ConfigLayerService,
    request: CommitRequest,
) -> Result<CommitReceipt, ApiError> {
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
    let surface = service.select_surface(None)?;
    let repo_port = service.intent_repo().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "no intent repository adapter is bound",
        ))
    })?;
    let evidence_store = service.evidence_store().ok_or_else(|| {
        ApiError::from(NodError::config_layer(
            "config.repository_unsupported",
            "no evidence store adapter is bound",
        ))
    })?;
    if let Some(raw) = &request.branch {
        if !raw.trim().is_empty() {
            BranchName::parse(raw)?;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(PROPOSE_TOTAL_TIMEOUT_SECS);
    let _lock = repo_port
        .lock(&request.repo, Duration::from_secs(5))
        .await?;
    let record = match request.proposal_digest.as_deref() {
        Some(digest) => evidence_store.get(&request.repo, digest).await?,
        None => evidence_store.latest(&request.repo).await?,
    };
    let Some(record) = record else {
        if request.reprove {
            return execute_reprove(service, &surface, &repo_port, &request, deadline).await;
        }
        return Err(ApiError::from(NodError::config_layer(
            "config.evidence_missing",
            "no evidence record exists for this proposal",
        ))
        .with_hint(
            "run `nod config commit --reprove` to prove and commit the current intent changes",
        ));
    };
    commit_with_record(
        service,
        &surface,
        &repo_port,
        evidence_store,
        &request,
        record,
        deadline,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn commit_with_record(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    repo_port: &Arc<dyn IntentRepoPort>,
    evidence_store: Arc<dyn EvidenceStorePort>,
    request: &CommitRequest,
    record: EvidenceRecord,
    deadline: Instant,
) -> Result<CommitReceipt, ApiError> {
    let target = resolve_target(&request.branch, &record.proposal_digest)?;
    let message = build_message(
        service,
        request,
        &record.operation,
        &record.reason,
        &record.proposal_digest,
        &record.intent_set_digest,
        &record.actor,
        &record.reverts,
        record.patch_digest.as_deref(),
        record.touched_paths.len(),
        &target,
    )?;
    let rendered = message.render();
    let head = repo_port.head_ref(&request.repo).await?;
    // Crash recovery: a prior run updated the ref but crashed before restore.
    if let CommitTarget::CurrentBranch = target {
        if head.commit != record.head_commit {
            if let Ok(info) = repo_port.rev_info(&request.repo, &head.commit).await {
                if info.tree == record.proven_tree
                    && info.parents == vec![record.head_commit.clone()]
                {
                    return finish_recovery(
                        repo_port,
                        evidence_store,
                        &request.repo,
                        &record,
                        info.commit,
                        head.branch,
                        false,
                        rendered,
                    )
                    .await;
                }
            }
            return Err(NodError::config_layer(
                "config.head_moved",
                format!(
                    "HEAD moved from {} to {} since the proposal was proved",
                    record.head_commit, head.commit
                ),
            )
            .into());
        }
        if head.branch.is_none() {
            return Err(NodError::config_layer(
                "config.head_detached",
                "HEAD is detached; use --branch or check out a branch before committing",
            )
            .into());
        }
    } else if let CommitTarget::NewBranch(branch) = &target {
        if head.commit != record.head_commit {
            return Err(NodError::config_layer(
                "config.head_moved",
                format!(
                    "HEAD moved from {} to {} since the proposal was proved",
                    record.head_commit, head.commit
                ),
            )
            .into());
        }
        if let Ok(info) = repo_port.rev_info(&request.repo, &branch.ref_name()).await {
            if info.tree == record.proven_tree && info.parents == vec![record.head_commit.clone()] {
                return finish_recovery(
                    repo_port,
                    evidence_store,
                    &request.repo,
                    &record,
                    info.commit,
                    Some(branch.as_str().to_string()),
                    true,
                    rendered,
                )
                .await;
            }
            return Err(NodError::config_layer(
                "config.branch_exists",
                format!("branch `{branch}` already exists"),
            )
            .into());
        }
    }
    let index_tree = repo_port.index_tree(&request.repo).await?;
    if index_tree != record.proven_tree {
        return Err(NodError::config_layer(
            "config.commit_tree_mismatch",
            format!(
                "index tree {} does not equal the proven tree {}",
                index_tree, record.proven_tree
            ),
        )
        .into());
    }
    let clean = repo_port
        .tracked_clean_except(&request.repo, &record.touched_paths)
        .await?;
    if !clean {
        return Err(NodError::config_layer(
            "config.commit_tree_mismatch",
            "working tree has unstaged edits on touched paths or tracked changes outside touched paths",
        )
        .into());
    }
    // B4: every write requires complete anchor coverage before the write.
    let source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let _ = ensure_not_frozen(surface, &source)?;
    let (env, systems) = discover_with_env(service, surface, &source, deadline).await?;
    let anchor_report =
        anchor_coverage_for(service, surface, &source, &systems, &env, deadline).await?;
    ensure_complete(&anchor_report)?;
    let spec = CommitSpec {
        head: record.head_commit.clone(),
        tree: index_tree,
        target,
        message: rendered.clone(),
        proposal_digest: record.proposal_digest.clone(),
        intent_set_digest: record.intent_set_digest.clone(),
        operation: record.operation.clone(),
        reverts: record.reverts.clone(),
        touched_paths: record.touched_paths.clone(),
    };
    let mut receipt = repo_port.commit(&request.repo, &spec).await?;
    repo_port
        .restore_to_head(&request.repo, &record.touched_paths)
        .await?;
    evidence_store
        .remove(&request.repo, &record.proposal_digest)
        .await?;
    receipt.restored = true;
    receipt.recovered = false;
    receipt.message = rendered;
    Ok(receipt)
}

#[allow(clippy::too_many_arguments)]
async fn finish_recovery(
    repo_port: &Arc<dyn IntentRepoPort>,
    evidence_store: Arc<dyn EvidenceStorePort>,
    repo: &Path,
    record: &EvidenceRecord,
    commit: String,
    branch: Option<String>,
    branch_created: bool,
    message: String,
) -> Result<CommitReceipt, ApiError> {
    repo_port
        .restore_to_head(repo, &record.touched_paths)
        .await?;
    evidence_store.remove(repo, &record.proposal_digest).await?;
    Ok(CommitReceipt {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        commit,
        tree: record.proven_tree.clone(),
        branch,
        branch_created,
        proposal_digest: record.proposal_digest.clone(),
        intent_set_digest: record.intent_set_digest.clone(),
        operation: record.operation.clone(),
        reverts: record.reverts.clone(),
        touched_paths: record.touched_paths.clone(),
        restored: true,
        recovered: true,
        message,
    })
}

async fn execute_reprove(
    service: &ConfigLayerService,
    surface: &Arc<dyn SurfaceAdapterPort>,
    repo_port: &Arc<dyn IntentRepoPort>,
    request: &CommitRequest,
    deadline: Instant,
) -> Result<CommitReceipt, ApiError> {
    let candidate_source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let detection = ensure_not_frozen(surface, &candidate_source)?;
    if matches!(detection, LoaderFileDetection::Modified { .. }) {
        return Err(NodError::config_layer(
            "config.loader_unrecognized",
            "nod/loader.nix exists but does not match canonical loader v1 (loader_modified)",
        )
        .into());
    }
    let head = repo_port.head_ref(&request.repo).await?;
    let base_source = service
        .source_fetch
        .source_at_revision(&request.repo, &head.commit)
        .await?;
    let before_set = repo_port.read_intents(&base_source).await?;
    let after_set = repo_port.read_intents(&candidate_source).await?;
    let all_ids: BTreeSet<IntentId> = before_set
        .documents
        .keys()
        .chain(after_set.documents.keys())
        .cloned()
        .collect();
    let mut touched_ids = Vec::new();
    let mut touched_paths = Vec::new();
    for id in all_ids {
        if before_set.get(&id) != after_set.get(&id) {
            touched_paths.push(NodPath::intent(&id).as_str().to_string());
            touched_ids.push(id);
        }
    }
    touched_paths.sort();
    if touched_paths.is_empty() {
        return Err(NodError::config_layer(
            "config.commit_tree_mismatch",
            "no intent changes were found between HEAD and the working tree",
        )
        .into());
    }
    let mut in_scope: BTreeSet<String> = BTreeSet::new();
    let mut target_paths: BTreeSet<nod_domain::config_layer::OptionPath> = BTreeSet::new();
    for id in &touched_ids {
        let document = after_set
            .get(id)
            .or_else(|| before_set.get(id))
            .ok_or_else(|| {
                NodError::config_layer("config.intent_not_found", format!("intent `{id}`"))
            })?;
        validate_document(document)?;
        for system in &document.scope.systems {
            in_scope.insert(system.clone());
        }
        if let Some(path) = &document.path {
            target_paths.insert(path.clone());
        }
    }
    let in_scope_vec: Vec<String> = in_scope.into_iter().collect();
    let target_paths_vec: Vec<_> = target_paths.into_iter().collect();
    let (env, systems) = discover_with_env(service, surface, &candidate_source, deadline).await?;
    for system in &in_scope_vec {
        if !systems.iter().any(|entry| entry.name == *system) {
            return Err(NodError::config_layer(
                "config.system_not_found",
                format!("system '{system}' was not discovered"),
            )
            .into());
        }
    }
    let anchor_report = anchor_coverage_for(
        service,
        surface,
        &candidate_source,
        &systems,
        &env,
        deadline,
    )
    .await?;
    ensure_complete(&anchor_report)?;
    let mut writes = Vec::with_capacity(touched_ids.len());
    for id in &touched_ids {
        let path = NodPath::intent(id);
        match after_set.get(id) {
            Some(document) => {
                writes.push(WorkspaceWrite::write(path, canonical_bytes(document)?));
            }
            None => writes.push(WorkspaceWrite::delete(path)),
        }
    }
    let receipt = repo_port.write_paths(&request.repo, &writes).await?;
    let clean = match repo_port
        .tracked_clean_except(&request.repo, &touched_paths)
        .await
    {
        Ok(clean) => clean,
        Err(error) => {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(error.into());
        }
    };
    if !clean {
        let _ = repo_port.restore(&request.repo, &receipt).await;
        return Err(NodError::config_layer(
            "config.commit_tree_mismatch",
            "working tree has tracked changes outside the touched intent paths",
        )
        .into());
    }
    let mut check_service = service.clone();
    check_service.limits.total_timeout_secs = PROPOSE_TOTAL_TIMEOUT_SECS;
    let check_request = CheckRequest {
        repo: request.repo.clone(),
        base: None,
        surface: None,
        system: None,
        paths: target_paths_vec,
        raw: false,
        depth: CheckDepth::Full,
        base_source: None,
        scope_systems: Some(in_scope_vec.clone()),
        inventory: None,
        brings: false,
        compare_alternatives: false,
    };
    let check = match check_config::execute(&check_service, check_request).await {
        Ok(report) => report,
        Err(error) => {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(error);
        }
    };
    let gate = nod_domain::config_intent::write_gate(&check, &in_scope_vec);
    if !gate.satisfied {
        let _ = repo_port.restore(&request.repo, &receipt).await;
        let codes = gate
            .blocking
            .iter()
            .map(|failure| failure.code.clone())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(NodError::config_layer(
            "config.commit_failed",
            format!("reprove write gate is not satisfied: {codes}"),
        )
        .into());
    }
    let lock_digest = service
        .source_fetch
        .lock_digest(&candidate_source)
        .await
        .unwrap_or_else(|_| "none".to_string());
    let loader = loader_summary_from_detection(&surface.loader_file_detection(&candidate_source));
    let mut resolved_scope = BTreeMap::new();
    for name in system_names(&systems) {
        resolved_scope.insert(name.clone(), expected_markers(&after_set, &name));
    }
    let digest_input = ProposalDigestInput {
        base_digest: source_digest(&base_source),
        lock_digest,
        intent_set_digest: intent_set_digest(&after_set),
        loader_version: loader.version.clone().unwrap_or_else(|| "none".to_string()),
        resolved_scope,
        environment_digest: environment_digest(&check.environment),
    };
    let computed_digest = ProposalDigest::compute(&digest_input);
    let proposal_digest = request
        .proposal_digest
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| computed_digest.as_str().to_string());
    let target = resolve_target(&request.branch, &proposal_digest)?;
    let reasons: Vec<String> = touched_ids
        .iter()
        .filter_map(|id| after_set.get(id).or_else(|| before_set.get(id)))
        .map(|document| document.reason.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let reason = if reasons.is_empty() {
        String::new()
    } else {
        reasons.join("; ")
    };
    let message = build_message(
        service,
        request,
        "propose",
        &reason,
        &proposal_digest,
        &intent_set_digest(&after_set),
        &request.actor,
        &[],
        None,
        touched_paths.len(),
        &target,
    )?;
    let rendered = message.render();
    if let CommitTarget::NewBranch(branch) = &target {
        if repo_port
            .rev_info(&request.repo, &branch.ref_name())
            .await
            .is_ok()
        {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(NodError::config_layer(
                "config.branch_exists",
                format!("branch `{branch}` already exists"),
            )
            .into());
        }
    }
    let index_tree = match repo_port.index_tree(&request.repo).await {
        Ok(tree) => tree,
        Err(error) => {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(error.into());
        }
    };
    let spec = CommitSpec {
        head: head.commit.clone(),
        tree: index_tree,
        target,
        message: rendered.clone(),
        proposal_digest,
        intent_set_digest: intent_set_digest(&after_set),
        operation: "propose".to_string(),
        reverts: Vec::new(),
        touched_paths: touched_paths.clone(),
    };
    let mut receipt = match repo_port.commit(&request.repo, &spec).await {
        Ok(receipt) => receipt,
        Err(error) => {
            let _ = repo_port.restore(&request.repo, &receipt).await;
            return Err(error.into());
        }
    };
    repo_port
        .restore_to_head(&request.repo, &touched_paths)
        .await?;
    receipt.restored = true;
    receipt.recovered = false;
    receipt.message = rendered;
    Ok(receipt)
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
