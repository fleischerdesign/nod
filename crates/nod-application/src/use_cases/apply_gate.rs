//! Plan-hash-bound config apply gate checks (CFG-4c E15/E16).

use std::path::Path;
use std::sync::Arc;

use crate::context::AppContext;
use nod_domain::config_intent::environment_digest;
use nod_domain::config_layer::{ConfigApplyGate, LoaderFileDetection};
use nod_domain::errors::NodError;
use nod_domain::gitops::{GitOpsPlanConfigGate, SourceSnapshot};
use nod_domain::rollout::{GitOpsRolloutPhase, GitOpsRolloutState};

fn gate_error(code: &str, detail: impl Into<String>) -> NodError {
    NodError::config_layer(code, detail)
}

fn loader_identity(detection: &LoaderFileDetection) -> (Option<String>, Option<String>) {
    match detection {
        LoaderFileDetection::Canonical { version, digest } => {
            (Some(version.clone()), Some(digest.clone()))
        }
        LoaderFileDetection::Modified { digest } | LoaderFileDetection::Frozen { digest } => {
            (None, Some(digest.clone()))
        }
        LoaderFileDetection::Missing | LoaderFileDetection::Unknown => (None, None),
    }
}

/// Validates the required apply gate for a fresh plan after closures were
/// resolved and before any build/transfer/activation. Returns the plan's gate
/// binding when the gate is required.
pub(crate) async fn check_plan_apply_gate(
    ctx: &Arc<AppContext>,
    flake_path: &Path,
    declared: &[(String, String)],
    source_snapshot: &SourceSnapshot,
) -> Result<Option<GitOpsPlanConfigGate>, NodError> {
    if ctx.config_apply_gate() != ConfigApplyGate::Required {
        return Ok(None);
    }
    let service = ctx.config_layer().ok_or_else(|| {
        gate_error(
            "config.apply_gate_missing",
            "configuration layer service is unavailable; run `nod config gate --base <deployed>`",
        )
    })?;
    let store = service.evidence_store().ok_or_else(|| {
        gate_error(
            "config.apply_gate_missing",
            "no gate record store is bound; run `nod config gate --base <deployed>`",
        )
    })?;
    let current_source = service.source_fetch.working_tree_source(flake_path).await?;
    if current_source.dirty {
        return Err(gate_error(
            "config.apply_gate_dirty_checkout",
            "working tree has tracked changes; the config apply gate requires a clean checkout",
        ));
    }
    let revision = source_snapshot.revision.clone();
    let mut records = store.list_gates(flake_path).await?;
    if records.is_empty() {
        if let Some(latest) = store.latest_gate(flake_path).await? {
            records.push(latest);
        }
    }
    let record = records
        .into_iter()
        .find(|record| record.decision.satisfied && record.revision_commit == revision)
        .ok_or_else(|| {
            gate_error(
                "config.apply_gate_missing",
                format!(
                    "no matching config gate record for revision `{revision}`; run `nod config gate --base <deployed>` (re-running `config_gate` reproduces the same digest for an unchanged proof)"
                ),
            )
        })?;

    let mut base_unverified = true;
    if let Some(rollout_store) = ctx.gitops_rollout() {
        if let Ok(Some(saved)) = rollout_store.load().await {
            if let Some(verified_base) = verified_rollout_base(Some(&saved)) {
                if record.base_commit != verified_base {
                    return Err(gate_error(
                        "config.apply_gate_base_mismatch",
                        format!(
                            "gate base `{}` does not match last rollout revision `{}`",
                            record.base_commit, verified_base
                        ),
                    ));
                }
                base_unverified = false;
            }
        }
    }

    let lock_digest = service
        .source_fetch
        .lock_digest(&current_source)
        .await
        .unwrap_or_else(|_| "none".to_string());
    if lock_digest != record.lock_digest {
        return Err(gate_error(
            "config.apply_gate_stale",
            "flake.lock digest changed since the gate record was created",
        ));
    }
    let surface = service.select_surface(None)?;
    let (loader_version, loader_digest) =
        loader_identity(&surface.loader_file_detection(&current_source));
    if loader_version != record.loader_version || loader_digest != record.loader_digest {
        return Err(gate_error(
            "config.apply_gate_stale",
            "loader version or digest changed since the gate record was created",
        ));
    }
    let env = surface
        .eval_environment(&current_source)
        .await
        .map_err(|error| {
            gate_error(
                "config.apply_gate_stale",
                format!("evaluator environment probe failed for apply gate: {error}"),
            )
        })?;
    if environment_digest(&env) != record.environment_digest {
        return Err(gate_error(
            "config.apply_gate_stale",
            "evaluator environment digest changed since the gate record was created",
        ));
    }

    for (system, drv_path) in declared {
        let entry = record
            .systems
            .iter()
            .find(|entry| entry.system == *system)
            .ok_or_else(|| {
                gate_error(
                    "config.apply_gate_target_unknown",
                    format!(
                        "plan target `{system}` is not present in gate record `{}`",
                        record.gate_digest
                    ),
                )
            })?;
        let recorded = entry.drv_path.as_deref().ok_or_else(|| {
            gate_error(
                "config.apply_gate_drv_mismatch",
                format!("gate record has no drvPath for system `{system}`"),
            )
        })?;
        if recorded != drv_path {
            return Err(gate_error(
                "config.apply_gate_drv_mismatch",
                format!(
                    "plan drvPath `{drv_path}` for `{system}` does not match gate record drvPath `{recorded}`"
                ),
            ));
        }
    }
    Ok(Some(GitOpsPlanConfigGate {
        gate_digest: record.gate_digest,
        base_revision: record.base_commit,
        revision: record.revision_commit,
        base_unverified,
    }))
}

/// Re-verifies a resumed plan's gate record by digest (E16). If the record
/// was pruned the refusal says that re-running `config_gate` reproduces the
/// same digest.
pub(crate) async fn verify_resumed_apply_gate(
    ctx: &Arc<AppContext>,
    repo: &Path,
    gate: Option<&GitOpsPlanConfigGate>,
    plan_revision: &str,
    declared: &[(String, String)],
) -> Result<(), NodError> {
    if ctx.config_apply_gate() != ConfigApplyGate::Required {
        return Ok(());
    }
    let gate = gate.ok_or_else(|| {
        gate_error(
            "config.apply_gate_missing",
            "resumed rollout plan carries no config gate binding; run `nod config gate --base <deployed>`",
        )
    })?;
    let service = ctx.config_layer().ok_or_else(|| {
        gate_error(
            "config.apply_gate_missing",
            "configuration layer service is unavailable; run `nod config gate --base <deployed>`",
        )
    })?;
    let store = service.evidence_store().ok_or_else(|| {
        gate_error(
            "config.apply_gate_missing",
            "no gate record store is bound; run `nod config gate --base <deployed>`",
        )
    })?;
    let record = store
        .get_gate(repo, &gate.gate_digest)
        .await?
        .ok_or_else(|| {
            gate_error(
                "config.apply_gate_missing",
                format!(
                    "gate record `{}` is missing or was pruned; re-running `nod config gate` reproduces the same digest",
                    gate.gate_digest
                ),
            )
        })?;
    if !record.decision.satisfied {
        return Err(gate_error(
            "config.apply_gate_missing",
            "the recorded config gate is not satisfied; run `nod config gate --base <deployed>`",
        ));
    }
    if record.revision_commit != gate.revision || gate.revision != plan_revision {
        return Err(gate_error(
            "config.apply_gate_stale",
            "gate record revision does not match the resumed plan revision",
        ));
    }
    for (system, drv_path) in declared {
        let entry = record
            .systems
            .iter()
            .find(|entry| entry.system == *system)
            .ok_or_else(|| {
                gate_error(
                    "config.apply_gate_target_unknown",
                    format!(
                        "resumed plan target `{system}` is not present in gate record `{}`",
                        record.gate_digest
                    ),
                )
            })?;
        let recorded = entry.drv_path.as_deref().ok_or_else(|| {
            gate_error(
                "config.apply_gate_drv_mismatch",
                format!("gate record has no drvPath for system `{system}`"),
            )
        })?;
        if recorded != drv_path {
            return Err(gate_error(
                "config.apply_gate_drv_mismatch",
                format!(
                    "resumed plan drvPath `{drv_path}` for `{system}` does not match gate record drvPath `{recorded}`"
                ),
            ));
        }
    }
    Ok(())
}

/// Returns the saved rollout revision only when that rollout completed
/// successfully; failed, aborted and incomplete rollouts never verify a base.
fn verified_rollout_base(saved: Option<&GitOpsRolloutState>) -> Option<&str> {
    let saved = saved?;
    (saved.phase == GitOpsRolloutPhase::Completed && !saved.revision.is_empty())
        .then_some(saved.revision.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::control::ScopeSummary;
    use nod_domain::gitops::{
        GitOpsAuthority, GitOpsDistribution, GitOpsSource, GitOpsWaves, GITOPS_PLAN_SCHEMA_VERSION,
    };
    use nod_domain::time::from_unix_secs;

    fn rollout(phase: GitOpsRolloutPhase, revision: &str) -> GitOpsRolloutState {
        let plan = nod_domain::gitops::GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".into(),
            revision: revision.into(),
            source: GitOpsSource {
                remote: "origin".into(),
                branch: "main".into(),
                revision: revision.into(),
                source_path: "/nix/store/source".into(),
                digest: None,
                pinned: true,
            },
            scope: ScopeSummary::default(),
            targets: Vec::new(),
            build_groups: Vec::new(),
            distribution: Vec::<GitOpsDistribution>::new(),
            waves: GitOpsWaves {
                strategy: "all".into(),
                batch_size: 0,
                concurrency: 1,
                fail_fast: false,
                auto_rollback: false,
                canary_host: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
                last_hosts: Vec::new(),
                waves: Vec::new(),
            },
            authority: GitOpsAuthority::default(),
            distributed_build: None,
            integrations: Vec::new(),
            config_gate: None,
            plan_hash: String::new(),
        };
        let mut state = GitOpsRolloutState::from_plan(&plan, from_unix_secs(1_700_000_000));
        state.phase = phase;
        state.revision = revision.into();
        state
    }

    #[test]
    fn only_a_completed_rollout_with_a_revision_verifies_the_gate_base() {
        let completed = rollout(GitOpsRolloutPhase::Completed, "base-rev");
        assert_eq!(verified_rollout_base(Some(&completed)), Some("base-rev"));
        assert_eq!(verified_rollout_base(None), None);
        assert_eq!(
            verified_rollout_base(Some(&rollout(GitOpsRolloutPhase::Completed, ""))),
            None
        );
        for phase in [
            GitOpsRolloutPhase::Planned,
            GitOpsRolloutPhase::Building,
            GitOpsRolloutPhase::Activating,
            GitOpsRolloutPhase::RollingBack,
            GitOpsRolloutPhase::Failed,
            GitOpsRolloutPhase::Aborted,
        ] {
            assert_eq!(
                verified_rollout_base(Some(&rollout(phase, "base-rev"))),
                None,
                "{phase:?}"
            );
        }
    }
}
