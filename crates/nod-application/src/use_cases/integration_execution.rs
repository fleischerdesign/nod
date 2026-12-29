//! Shared integration declaration resolution, digests and reconcile execution.
//!
//! The daemon integration workers and the GitOps rollout integration nodes use
//! this module, so lock acquisition, ownership persistence, audit, rollback
//! plan recording and result classification live in exactly one place.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::context::AppContext;
use crate::use_cases::reconcile::{self, ReconcileOptions, ReconcileReport};
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::control::IntegrationRunOutcome;
use nod_domain::desired::Desired;
use nod_domain::errors::NodError;
use nod_domain::event::RunId;
use nod_domain::governance::plan_hash;
use nod_domain::integration_revision::{IntegrationRevisionHistory, IntegrationVerifiedRevision};
use nod_domain::ownership::{Ownership, OwnershipSink};
use nod_domain::policy::Policy;
use nod_domain::ports::integration_runtime::{
    IntegrationDeclaration, IntegrationDeclarationPort, IntegrationStatePort,
};
use nod_domain::provider::{Change, IntegrationFailurePolicy, IntegrationOrder, RollbackPlan};
use nod_domain::sync::now_secs;

/// One declaration with its desired document resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedIntegration {
    /// Integration name (declaration key).
    pub name: String,
    /// Provider adapter executable.
    pub command: PathBuf,
    /// Settings passed to the provider (empty object by default).
    pub settings: serde_json::Value,
    /// Resolved desired state, when declared.
    pub desired: Option<Desired>,
    /// Whether a run may apply changes.
    pub apply: bool,
    /// Daemon cadence in seconds.
    pub interval_secs: u64,
    /// Per-operation timeout in seconds.
    pub timeout_secs: u64,
    /// Ordering relative to host sweeps.
    pub order: IntegrationOrder,
    /// Environment variable names forwarded to the provider adapter.
    pub env: Vec<String>,
    /// Environment files declaring the allowlisted variables.
    pub env_files: Vec<PathBuf>,
    /// Deletion policy.
    pub policy: Policy,
    /// Other integrations this integration depends on.
    pub depends_on: Vec<String>,
    /// Rollout-coupled failure policy.
    pub failure_policy: IntegrationFailurePolicy,
    /// Explicit host placement; `None` matches every host.
    pub runs_on: Option<String>,
}

impl ResolvedIntegration {
    /// Whether this declaration applies to `hostname`.
    pub fn matches_hostname(&self, hostname: &str) -> bool {
        match &self.runs_on {
            None => true,
            Some(host) => !hostname.is_empty() && host == hostname,
        }
    }

    /// Canonical digest of the declaration, including resolved desired state
    /// and declaration metadata but never environment-file contents or values.
    pub fn digest(&self) -> String {
        declaration_digest(self)
    }
}

/// Whether a reconcile report is a successful verified applied run.
///
/// The predicate is deliberately explicit: the run must have requested apply,
/// refused nothing, failed nothing, and verified every desired resource after
/// applying. An unchanged apply run (`apply=true` with no changes) is still a
/// verified declaration snapshot; a plan-only run is not.
pub fn is_verified_apply(apply: bool, report: &ReconcileReport) -> bool {
    apply
        && report.refused.is_empty()
        && report.failed.is_empty()
        && report.verified == report.desired
}

/// Builds the verified declaration snapshot for `entry`.
pub fn verified_revision_from_entry(
    entry: &ResolvedIntegration,
    revision: &str,
    verified_at: u64,
) -> Option<IntegrationVerifiedRevision> {
    if revision.is_empty() {
        return None;
    }
    let desired = entry.desired.clone()?;
    Some(IntegrationVerifiedRevision {
        revision: revision.to_string(),
        verified_at,
        command: entry.command.clone(),
        settings: entry.settings.clone(),
        desired,
        apply: entry.apply,
        interval_secs: entry.interval_secs,
        timeout_secs: entry.timeout_secs,
        order: entry.order,
        env: entry.env.clone(),
        env_files: entry.env_files.clone(),
        policy: entry.policy.clone(),
        depends_on: entry.depends_on.clone(),
        failure_policy: entry.failure_policy,
        runs_on: entry.runs_on.clone(),
    })
}

/// Rebuilds the runtime declaration from a verified history snapshot.
///
/// Credential values are never part of the snapshot; the historical
/// environment names and environment-file paths are used, and their current
/// contents are read at execution time.
pub fn resolved_from_verified_revision(
    name: &str,
    revision: &IntegrationVerifiedRevision,
) -> ResolvedIntegration {
    ResolvedIntegration {
        name: name.to_string(),
        command: revision.command.clone(),
        settings: if revision.settings.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            revision.settings.clone()
        },
        desired: Some(revision.desired.clone()),
        apply: true,
        interval_secs: revision.interval_secs,
        timeout_secs: revision.timeout_secs,
        order: revision.order,
        env: revision.env.clone(),
        env_files: revision.env_files.clone(),
        policy: revision.policy.clone(),
        depends_on: revision.depends_on.clone(),
        failure_policy: revision.failure_policy,
        runs_on: revision.runs_on.clone(),
    }
}

/// A versioned snapshot of resolved integration declarations.
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationSnapshot {
    /// Pinned revision label (`<git revision>` or `local:<digest>`).
    pub revision: String,
    /// Resolved declarations in name order.
    pub entries: Vec<ResolvedIntegration>,
}

/// Resolves every declaration's desired document, preserving name order.
pub fn resolve_declarations(
    port: &dyn IntegrationDeclarationPort,
    declarations: Vec<IntegrationDeclaration>,
) -> Result<Vec<ResolvedIntegration>, NodError> {
    let mut entries = Vec::with_capacity(declarations.len());
    for declaration in declarations {
        let settings = declaration.settings_or_empty();
        let desired = match &declaration.desired {
            Some(source) => Some(port.resolve_desired(source).map_err(|error| {
                NodError::config(format!("{error} (integration {})", declaration.name))
            })?),
            None => None,
        };
        entries.push(ResolvedIntegration {
            name: declaration.name,
            command: declaration.command,
            settings,
            desired,
            apply: declaration.apply,
            interval_secs: declaration.interval_secs,
            timeout_secs: declaration.timeout_secs,
            order: declaration.order,
            env: declaration.env,
            env_files: declaration.env_files,
            policy: declaration.policy,
            depends_on: declaration.depends_on,
            failure_policy: declaration.failure_policy,
            runs_on: declaration.runs_on,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

/// Loads and resolves a declaration snapshot.
///
/// `revision` pins the snapshot label; when absent, a deterministic local
/// digest of the declarations and desired documents is used.
pub async fn load_integration_snapshot(
    port: &dyn IntegrationDeclarationPort,
    flake_path: &Path,
    config: Option<&Path>,
    revision: Option<&str>,
) -> Result<IntegrationSnapshot, NodError> {
    let declarations = port.declarations(flake_path, config).await?;
    let entries = resolve_declarations(port, declarations)?;
    let revision = match revision {
        Some(revision) => revision.to_string(),
        None => local_snapshot_revision(&entries),
    };
    Ok(IntegrationSnapshot { revision, entries })
}

/// Canonical digest of one declaration.
pub fn declaration_digest(entry: &ResolvedIntegration) -> String {
    #[derive(Serialize)]
    struct DigestInput<'a> {
        name: &'a str,
        command: String,
        settings: &'a serde_json::Value,
        desired: Option<&'a Desired>,
        policy: &'a Policy,
        apply: bool,
        order: IntegrationOrder,
        depends_on: Vec<&'a str>,
        failure_policy: IntegrationFailurePolicy,
        timeout_secs: u64,
        interval_secs: u64,
        env: Vec<&'a str>,
        env_files: Vec<String>,
        runs_on: Option<&'a str>,
    }

    let mut depends_on: Vec<&str> = entry.depends_on.iter().map(String::as_str).collect();
    depends_on.sort();
    depends_on.dedup();
    let mut env: Vec<&str> = entry.env.iter().map(String::as_str).collect();
    env.sort();

    plan_hash(&DigestInput {
        name: &entry.name,
        command: entry.command.to_string_lossy().into_owned(),
        settings: &entry.settings,
        desired: entry.desired.as_ref(),
        policy: &entry.policy,
        apply: entry.apply,
        order: entry.order,
        depends_on,
        failure_policy: entry.failure_policy,
        timeout_secs: entry.timeout_secs,
        interval_secs: entry.interval_secs,
        env,
        env_files: entry
            .env_files
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        runs_on: entry.runs_on.as_deref(),
    })
}

/// Deterministic local snapshot revision: `local:<sha256 prefix>`.
pub fn local_snapshot_revision(entries: &[ResolvedIntegration]) -> String {
    let mut pairs: Vec<(String, String)> = entries
        .iter()
        .map(|entry| (entry.name.clone(), entry.digest()))
        .collect();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let digest = plan_hash(&pairs);
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let prefix = hex.get(..12).unwrap_or(hex);
    format!("local:{prefix}")
}

/// Structured outcome of one integration reconcile execution.
#[derive(Debug, Clone)]
pub struct IntegrationRunResult {
    /// Integration name.
    pub name: String,
    /// Provider adapter implementation version, when a provider ran.
    pub version: String,
    /// Classified terminal outcome.
    pub outcome: IntegrationRunOutcome,
    /// Revision label the run was bound to.
    pub revision: String,
    /// Deterministic plan digest, when a plan was produced.
    pub plan_hash: String,
    /// Changes the provider proposed.
    pub changes: Vec<Change>,
    /// Desired resource count (including derived), when a plan was produced.
    pub desired: usize,
    /// Planned change count.
    pub planned: usize,
    /// Approved change count.
    pub approved: usize,
    /// Applied change count.
    pub applied: usize,
    /// Verified desired resource count.
    pub verified: usize,
    /// Refusals with reasons.
    pub refused: Vec<String>,
    /// Failed changes with reasons.
    pub failed: Vec<String>,
    /// Operator-facing detail, when there is one.
    pub detail: Option<String>,
    /// Failure detail, when the run did not succeed.
    pub error: Option<String>,
    /// Failure condition (for example `auth` or `rate-limited`).
    pub condition: Option<String>,
    /// Provider-provided retry delay, when any.
    pub retry_after: Option<Duration>,
    /// Whether the run was a successful verified apply (see [`is_verified_apply`]).
    pub verified_complete: bool,
    /// Whether a rollback plan was persisted.
    pub rollback_recorded: bool,
    /// Whether the run failed before/while opening or reconciling (schedule
    /// backoff follows this; per-change failures in a produced report do not).
    pub task_failed: bool,
}

struct PortOwnershipSink<'a> {
    state: &'a dyn IntegrationStatePort,
    state_dir: &'a Path,
}

impl OwnershipSink for PortOwnershipSink<'_> {
    fn persist(&self, record: &Ownership) -> Result<(), NodError> {
        self.state.save_ownership(self.state_dir, record)
    }
}

/// How the shared executor treats verified declaration history on success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryMode {
    /// Record a successful verified applied run as the active snapshot.
    Record,
    /// Make the run's revision active (truncate to it when known, otherwise
    /// record it) without pushing a duplicate of an older revision.
    Converge,
}

/// Executes one integration run through the shared lock/ownership/plan/audit
/// pipeline.
pub async fn execute_integration(
    ctx: &AppContext,
    entry: &ResolvedIntegration,
    state_dir: &Path,
    revision: &str,
) -> IntegrationRunResult {
    execute_integration_inner(
        ctx,
        entry,
        state_dir,
        revision,
        entry.apply,
        HistoryMode::Record,
    )
    .await
}

/// Executes one rollback-convergence run against a historical declaration.
///
/// The target snapshot's policy (protect and deletion budget) applies
/// unchanged. On a successful verified apply the per-integration history is
/// converged so the target revision becomes active.
pub async fn execute_integration_convergence(
    ctx: &AppContext,
    entry: &ResolvedIntegration,
    state_dir: &Path,
    revision: &str,
) -> IntegrationRunResult {
    execute_integration_inner(ctx, entry, state_dir, revision, true, HistoryMode::Converge).await
}

async fn execute_integration_inner(
    ctx: &AppContext,
    entry: &ResolvedIntegration,
    state_dir: &Path,
    revision: &str,
    apply: bool,
    history_mode: HistoryMode,
) -> IntegrationRunResult {
    let failure = |error: String, condition: Option<String>, retry_after: Option<Duration>| {
        IntegrationRunResult {
            name: entry.name.clone(),
            version: String::new(),
            outcome: IntegrationRunOutcome::Failed,
            revision: revision.to_string(),
            plan_hash: String::new(),
            changes: Vec::new(),
            desired: 0,
            planned: 0,
            approved: 0,
            applied: 0,
            verified: 0,
            refused: Vec::new(),
            failed: Vec::new(),
            detail: Some(error.clone()),
            error: Some(error),
            condition,
            retry_after,
            verified_complete: false,
            rollback_recorded: false,
            task_failed: true,
        }
    };

    let Some(desired) = &entry.desired else {
        return failure(
            format!("integration `{}` has no desired state declared", entry.name),
            None,
            None,
        );
    };
    let state_port = match ctx.integration_state() {
        Ok(port) => port,
        Err(error) => return failure(error.to_string(), None, None),
    };
    let _lock = match state_port.acquire_lock(state_dir, &entry.name) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::debug!(
                integration = %entry.name,
                %error,
                "another run holds the integration lock; deferring"
            );
            return IntegrationRunResult {
                name: entry.name.clone(),
                version: String::new(),
                outcome: IntegrationRunOutcome::Deferred,
                revision: revision.to_string(),
                plan_hash: String::new(),
                changes: Vec::new(),
                desired: 0,
                planned: 0,
                approved: 0,
                applied: 0,
                verified: 0,
                refused: Vec::new(),
                failed: Vec::new(),
                detail: Some(format!("integration lock busy: {error}")),
                error: None,
                condition: None,
                retry_after: None,
                verified_complete: false,
                rollback_recorded: false,
                task_failed: false,
            };
        }
    };
    let mut record = match state_port.load_ownership(state_dir, &entry.name) {
        Ok(record) => record,
        Err(error) => {
            tracing::warn!(
                integration = %entry.name,
                %error,
                "cannot read ownership record; using an empty record"
            );
            Ownership::default()
        }
    };
    record.integration = entry.name.clone();
    let sink = PortOwnershipSink {
        state: state_port.as_ref(),
        state_dir,
    };
    let provider_factory = match ctx.provider_factory() {
        Ok(factory) => factory,
        Err(error) => return failure(error.to_string(), None, None),
    };
    let started = Instant::now();
    let result = reconcile::execute_with_env_files(
        provider_factory.as_ref(),
        &entry.command,
        &entry.settings,
        desired,
        &record,
        &sink,
        ReconcileOptions { apply },
        &entry.policy,
        &entry.env,
        &entry.env_files,
        Duration::from_secs(entry.timeout_secs),
    )
    .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    match result {
        Ok(report) => {
            let verified_complete = is_verified_apply(apply, &report);
            let mut outcome = if !report.refused.is_empty() {
                IntegrationRunOutcome::Refused
            } else if !report.failed.is_empty() {
                IntegrationRunOutcome::Failed
            } else if report.applied > 0 {
                IntegrationRunOutcome::Applied
            } else if report.planned > 0 {
                IntegrationRunOutcome::Planned
            } else {
                IntegrationRunOutcome::Unchanged
            };
            let mut detail = if !report.failed.is_empty() {
                Some(report.failed.join("; "))
            } else if !report.refused.is_empty() {
                Some(report.refused.join("; "))
            } else {
                None
            };
            let mut history_failed = false;
            if verified_complete {
                let history_result = match history_mode {
                    HistoryMode::Record => record_verified_revision(
                        state_port.as_ref(),
                        state_dir,
                        entry,
                        revision,
                        now_secs(),
                    ),
                    HistoryMode::Converge => converge_verified_revision(
                        state_port.as_ref(),
                        state_dir,
                        entry,
                        revision,
                        now_secs(),
                    ),
                };
                if let Err(error) = history_result {
                    outcome = IntegrationRunOutcome::Failed;
                    history_failed = true;
                    let message = format!("cannot record verified declaration history: {error}");
                    detail = Some(message);
                }
            }
            let audit_outcome = match outcome {
                IntegrationRunOutcome::Refused => "refused",
                IntegrationRunOutcome::Failed => "failed",
                IntegrationRunOutcome::Applied => "applied",
                IntegrationRunOutcome::Planned => "planned",
                IntegrationRunOutcome::Unchanged => "unchanged",
                IntegrationRunOutcome::Deferred => "deferred",
            };
            tracing::info!(
                integration = %entry.name,
                revision = %revision,
                plan_hash = %report.plan_hash,
                observed = report.observed,
                unowned = report.unowned,
                planned = report.planned,
                derived = report.derived,
                approved = report.approved.len(),
                refused = report.refused.len(),
                applied = report.applied,
                failed = report.failed.len(),
                apply,
                "integration reconcile"
            );
            let mut audit =
                AuditEntry::new(&entry.name, AuditOperation::reconcile(), audit_outcome)
                    .with_duration_ms(duration_ms)
                    .with_actor(ctx.actor())
                    .with_run_id(Some(RunId::generate()));
            if !revision.is_empty() {
                audit = audit.with_revision(revision);
            }
            if !report.plan_hash.is_empty() {
                audit = audit.with_plan_hash(&report.plan_hash);
            }
            if let Some(detail) = &detail {
                audit = audit.with_detail(detail.clone());
            }
            record_audit(ctx, audit).await;

            if let Err(error) = {
                let mut ownership = report.ownership.clone();
                ownership.integration = entry.name.clone();
                state_port.save_ownership(state_dir, &ownership)
            } {
                tracing::warn!(
                    integration = %entry.name,
                    %error,
                    "cannot record the derived set"
                );
            }
            let rollback_recorded = apply && !report.inverse.is_empty();
            if rollback_recorded {
                let plan = RollbackPlan {
                    integration: entry.name.clone(),
                    applied_at: now_secs(),
                    changes: report.inverse.clone(),
                    revision: (!revision.is_empty()).then(|| revision.to_string()),
                };
                if let Err(error) = state_port.save_plan(state_dir, &plan) {
                    tracing::warn!(
                        integration = %entry.name,
                        %error,
                        "cannot record the rollback plan"
                    );
                }
            }
            let error = if history_failed {
                detail.clone()
            } else {
                match outcome {
                    IntegrationRunOutcome::Failed | IntegrationRunOutcome::Refused => {
                        detail.clone()
                    }
                    _ => None,
                }
            };
            IntegrationRunResult {
                name: entry.name.clone(),
                version: report.version,
                outcome,
                revision: revision.to_string(),
                plan_hash: report.plan_hash,
                changes: report.planned_changes,
                desired: report.desired,
                planned: report.planned,
                approved: report.approved.len(),
                applied: report.applied,
                verified: report.verified,
                refused: report.refused,
                failed: report.failed,
                detail,
                error,
                condition: None,
                retry_after: None,
                verified_complete: verified_complete && !history_failed,
                rollback_recorded,
                task_failed: history_failed,
            }
        }
        Err(error) => {
            let detail = error.to_string();
            let (condition, retry_after) = match &error {
                NodError::Auth { .. } => (Some("auth".to_string()), None),
                NodError::RateLimited {
                    retry_after_secs, ..
                } => (
                    Some("rate-limited".to_string()),
                    retry_after_secs.map(Duration::from_secs),
                ),
                _ => (None, None),
            };
            let mut audit = AuditEntry::new(&entry.name, AuditOperation::reconcile(), "failed")
                .with_duration_ms(duration_ms)
                .with_detail(detail.clone())
                .with_actor(ctx.actor())
                .with_run_id(Some(RunId::generate()));
            if !revision.is_empty() {
                audit = audit.with_revision(revision);
            }
            record_audit(ctx, audit).await;
            failure(detail, condition, retry_after)
        }
    }
}

/// Records a verified declaration snapshot as the newest history entry.
pub fn record_verified_revision(
    state: &dyn IntegrationStatePort,
    state_dir: &Path,
    entry: &ResolvedIntegration,
    revision: &str,
    verified_at: u64,
) -> Result<(), NodError> {
    let Some(verified) = verified_revision_from_entry(entry, revision, verified_at) else {
        return Ok(());
    };
    let mut history = state
        .load_revisions(state_dir, &entry.name)?
        .unwrap_or_else(|| IntegrationRevisionHistory::new(&entry.name));
    history.integration = entry.name.clone();
    history.record(verified);
    state.save_revisions(state_dir, &history)
}

/// Converges verified declaration history so `revision` is active.
///
/// A known revision truncates newer entries; an unknown revision is recorded
/// as the active snapshot. The caller only invokes this after a successful
/// verified apply, so refusal/failure leaves the history untouched.
pub fn converge_verified_revision(
    state: &dyn IntegrationStatePort,
    state_dir: &Path,
    entry: &ResolvedIntegration,
    revision: &str,
    verified_at: u64,
) -> Result<(), NodError> {
    if revision.is_empty() {
        return Err(NodError::config(
            "cannot converge verified declaration history without a revision",
        ));
    }
    let mut history = state
        .load_revisions(state_dir, &entry.name)?
        .unwrap_or_else(|| IntegrationRevisionHistory::new(&entry.name));
    history.integration = entry.name.clone();
    if !history.truncate_to(revision) {
        let Some(verified) = verified_revision_from_entry(entry, revision, verified_at) else {
            return Err(NodError::config(format!(
                "integration `{}` has no desired state to record at revision `{revision}`",
                entry.name
            )));
        };
        history.record(verified);
    }
    state.save_revisions(state_dir, &history)
}

async fn record_audit(ctx: &AppContext, mut entry: AuditEntry) {
    let Ok(store) = ctx.audit_store() else {
        return;
    };
    if entry.actor.is_none() {
        entry.actor = ctx.actor();
    }
    let host = entry.host.clone();
    if let Err(error) = store.record(entry).await {
        tracing::warn!(%error, %host, "failed to record integration audit entry");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::desired::Desired;
    use nod_domain::provider::{DesiredResource, IntegrationFailurePolicy, IntegrationOrder};
    use serde_json::json;

    fn entry(name: &str) -> ResolvedIntegration {
        ResolvedIntegration {
            name: name.to_string(),
            command: PathBuf::from("/usr/bin/provider"),
            settings: json!({"zone": "example.com"}),
            desired: Some(Desired {
                resources: vec![DesiredResource {
                    kind: "dns.record".into(),
                    id: "www".into(),
                    attributes: json!({"content": "192.0.2.1"}),
                }],
                absent: Vec::new(),
                derive: Vec::new(),
            }),
            apply: true,
            interval_secs: 300,
            timeout_secs: 60,
            order: IntegrationOrder::BeforeHosts,
            env: vec!["TOKEN".into()],
            env_files: vec![PathBuf::from("/run/secrets/a.env")],
            policy: Policy::default(),
            depends_on: Vec::new(),
            failure_policy: IntegrationFailurePolicy::Abort,
            runs_on: None,
        }
    }

    #[test]
    fn declaration_digest_is_sensitive_to_declared_fields_not_env_contents() {
        let base = entry("cloudflare");
        let digest = base.digest();
        assert!(digest.starts_with("sha256:"), "{digest}");

        let mut changed = base.clone();
        changed.settings = json!({"zone": "other.example"});
        assert_ne!(digest, changed.digest());

        let mut desired_changed = base.clone();
        desired_changed.desired.as_mut().unwrap().resources[0].attributes =
            json!({"content": "192.0.2.2"});
        assert_ne!(digest, desired_changed.digest());

        let mut env_added = base.clone();
        env_added.env.push("OTHER".into());
        assert_ne!(digest, env_added.digest());

        let mut env_file_changed = base.clone();
        env_file_changed.env_files = vec![PathBuf::from("/run/secrets/b.env")];
        assert_ne!(digest, env_file_changed.digest());

        let mut policy_changed = base.clone();
        policy_changed.policy.protect = vec!["www".into()];
        assert_ne!(digest, policy_changed.digest());

        let mut failure_changed = base.clone();
        failure_changed.failure_policy = IntegrationFailurePolicy::Continue;
        assert_ne!(digest, failure_changed.digest());

        let mut runs_on_changed = base.clone();
        runs_on_changed.runs_on = Some("node-a".into());
        assert_ne!(digest, runs_on_changed.digest());
    }

    #[test]
    fn local_snapshot_revision_is_deterministic_and_changes_with_declarations() {
        let first = vec![entry("a"), entry("b")];
        let second = vec![entry("b"), entry("a")];
        let revision = local_snapshot_revision(&first);
        assert!(revision.starts_with("local:"), "{revision}");
        assert_eq!(revision.len(), "local:".len() + 12);
        assert_eq!(revision, local_snapshot_revision(&second));
        let mut changed = first.clone();
        changed[0].apply = false;
        assert_ne!(revision, local_snapshot_revision(&changed));
    }

    #[test]
    fn verified_apply_predicate_requires_apply_no_failures_and_full_verification() {
        use crate::use_cases::reconcile::ReconcileReport;
        use nod_domain::ownership::Ownership;

        let base = ReconcileReport {
            integration: "example".into(),
            version: "0.1.0".into(),
            observed: 0,
            unowned: 0,
            desired: 2,
            derived: 0,
            derived_resources: Vec::new(),
            ownership: Ownership::default(),
            planned: 1,
            approved: Vec::new(),
            refused: Vec::new(),
            applied: 1,
            failed: Vec::new(),
            verified: 2,
            declared_deletions: 0,
            implicit_deletions: 0,
            conditions: Vec::new(),
            inverse: Vec::new(),
            planned_changes: Vec::new(),
            plan_hash: "sha256:plan".into(),
        };
        assert!(is_verified_apply(true, &base));
        assert!(!is_verified_apply(false, &base));

        let mut failed = base.clone();
        failed.failed = vec!["one: failed".into()];
        assert!(!is_verified_apply(true, &failed));

        let mut refused = base.clone();
        refused.refused = vec!["one: protected resource".into()];
        assert!(!is_verified_apply(true, &refused));

        let mut incomplete = base.clone();
        incomplete.verified = 1;
        assert!(!is_verified_apply(true, &incomplete));
    }

    #[test]
    fn history_conversion_preserves_declaration_fields_without_env_values() {
        let entry = entry("example");
        let verified = verified_revision_from_entry(&entry, "local:abc", 42).unwrap();
        assert_eq!(verified.revision, "local:abc");
        assert_eq!(verified.verified_at, 42);
        assert_eq!(verified.env, vec!["TOKEN".to_string()]);
        assert_eq!(
            verified.env_files,
            vec![PathBuf::from("/run/secrets/a.env")]
        );
        let restored = resolved_from_verified_revision("example", &verified);
        assert_eq!(restored.command, entry.command);
        assert_eq!(restored.settings, entry.settings);
        assert_eq!(restored.desired, entry.desired);
        assert_eq!(restored.policy, entry.policy);
        assert_eq!(restored.failure_policy, entry.failure_policy);
        assert_eq!(restored.runs_on, entry.runs_on);
        assert!(restored.apply);
        assert!(verified_revision_from_entry(&entry, "", 42).is_none());
    }

    #[test]
    fn runs_on_matches_only_the_named_host_and_none_matches_every_host() {
        let mut declaration = entry("example");
        assert!(declaration.matches_hostname(""));
        assert!(declaration.matches_hostname("node-a"));
        declaration.runs_on = Some("node-a".into());
        assert!(declaration.matches_hostname("node-a"));
        assert!(!declaration.matches_hostname("node-b"));
        assert!(!declaration.matches_hostname(""));
    }
}
