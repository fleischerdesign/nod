//! `nod reconcile`: observe, plan, approve, apply, verify (ADR-030).
//!
//! The provider describes the world; this use case decides what happens to it.
//! The policy is deliberately small and lives here, not in the provider:
//! a read-only provider may not change anything, and a destructive change on an
//! unowned resource is refused no matter who proposed it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::derive;
use crate::catalog::CapabilityId;
use crate::desired_validation::{validate_derived, validate_desired};
use crate::governance::{enforce_destructive, DestructiveCheck, PolicyPermit};
use crate::provider_settings::validate_settings;
use nod_domain::errors::NodError;
use nod_domain::governance::IntegrationPlanDigest;
use nod_domain::policy::Policy;
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::integration_runtime::ProviderFactoryPort;
use nod_domain::provider::{
    AppliedChange, Change, ChangeKind, Condition, DesiredResource, Handshake, InverseChange,
    ObservedResource,
};
use nod_domain::time::Timestamp;

/// Observer callback for integration reconcile progress steps.
pub type ReconcileObserver<'a> = &'a (dyn Fn(&str, Option<&str>) + Sync);

/// What a reconcile run should do.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReconcileOptions {
    /// Apply the approved changes instead of only showing them.
    pub apply: bool,
}

/// Governance gate passed into an apply run: verifies the plan hash and
/// consumes an approval after the provider planned and before any write.
#[derive(Clone)]
pub struct ReconcileGuard {
    /// Policy permit for `integration_apply`.
    pub permit: PolicyPermit,
    /// Approver patterns from the active policy.
    pub approvers: Vec<String>,
    /// Caller-supplied plan hash.
    pub provided_plan_hash: Option<String>,
    /// Caller-supplied approval id.
    pub approval_id: Option<String>,
    /// Evaluation time for expiry checks.
    pub now: Timestamp,
    /// Approval store, when bound.
    pub approvals: Option<Arc<dyn ApprovalStorePort>>,
    /// Audit store used for the preflight availability check.
    pub audit_store: Option<Arc<dyn AuditStorePort>>,
}

/// What one reconcile run produced.
#[derive(Debug, Clone)]
pub struct ReconcileReport {
    /// Integration name (declaration key, or the adapter name for an ad-hoc run).
    pub integration: String,
    /// Provider implementation version.
    pub version: String,
    /// Resources the provider reported.
    pub observed: usize,
    /// Declared resources that exist and match but do not carry the marker.
    pub unowned: usize,
    /// Resources the declaration asks for.
    pub desired: usize,
    /// Resources materialised by a declared derivation.
    pub derived: usize,
    /// The derived resources with their origin, for the plan display.
    pub derived_resources: Vec<derive::Derived>,
    /// The derived set this run declared, for the next run's budget.
    pub ownership: nod_domain::ownership::Ownership,
    /// Changes the provider proposed.
    pub planned: usize,
    /// Changes the policy approved.
    pub approved: Vec<Change>,
    /// Changes the policy refused, with the reason.
    pub refused: Vec<String>,
    /// Changes the provider reported as applied.
    pub applied: usize,
    /// Changes that failed, with the provider's classification.
    pub failed: Vec<String>,
    /// Desired resources that match the declaration after the run.
    pub verified: usize,
    /// Deletions the declaration authorized.
    pub declared_deletions: usize,
    /// Deletions the plan proposed without a declaration.
    pub implicit_deletions: usize,
    /// Conditions the provider reported, deduplicated across observe and apply.
    ///
    /// A condition is not an error: the provider can still observe and plan,
    /// but something about its credential or upstream limits needs attention.
    pub conditions: Vec<Condition>,
    /// Inverse of what was applied, for `nod integration rollback`.
    pub inverse: Vec<InverseChange>,
    /// All changes the provider proposed, in provider order.
    pub planned_changes: Vec<Change>,
    /// Deterministic digest of the planned changes.
    pub plan_hash: String,
}

/// Appends the conditions the provider has not reported yet.
fn merge_conditions(into: &mut Vec<Condition>, from: &[Condition]) {
    for condition in from {
        if !into.iter().any(|existing| existing == condition) {
            into.push(condition.clone());
        }
    }
}

/// Decides which proposed changes may run.
///
/// The rules, in order:
/// 1. A read-only provider changes nothing.
/// 2. A change to a resource the fleet does not own is refused — create,
///    update and delete alike. A foreign record is reported, never modified.
/// 3. A delete of a protected id is refused even when owned.
/// 4. A plan that would delete more **undeclared** resources than the cap is
///    refused as a whole, so nothing half-applies. A deletion the declaration
///    names in `absent`, or one a derivation rule produced and its own budget
///    allows, is authorized and does not consume the global cap; the cap exists
///    to bound a declaration bug, not an intention.
pub fn approve(
    handshake: &Handshake,
    changes: &[Change],
    policy: &Policy,
) -> (Vec<Change>, Vec<String>) {
    approve_declared(handshake, changes, policy, &Declared::default())
}

/// Decides which proposed changes may run, knowing which deletions the
/// declaration authorizes.
///
/// The forward path calls this; `approve` is the same decision without a
/// declaration context, which is what rollback and the policy tests need.
pub fn approve_declared(
    handshake: &Handshake,
    changes: &[Change],
    policy: &Policy,
    declared: &Declared,
) -> (Vec<Change>, Vec<String>) {
    let mut approved = Vec::new();
    let mut refused = Vec::new();

    for change in changes {
        let label = format!("{:?} {}", change.kind, change.resource.id);

        if !handshake.ownership.allows_writes() {
            refused.push(format!("{label}: provider is read-only"));
            continue;
        }
        if !change.owned {
            refused.push(format!("{label}: unowned resource"));
            continue;
        }
        if change.kind == ChangeKind::Delete && policy.is_protected(&change.resource.id) {
            refused.push(format!("{label}: protected resource"));
            continue;
        }

        approved.push(change.clone());
    }

    let mut implicit = 0usize;
    let mut explicit = 0usize;
    let mut derived: std::collections::BTreeMap<&str, (usize, usize)> =
        std::collections::BTreeMap::new();
    for change in &approved {
        if change.kind != ChangeKind::Delete {
            continue;
        }
        if declared.is_explicit(&change.resource.kind, &change.resource.id) {
            explicit += 1;
        } else if let Some((rule, budget)) =
            declared.derived_budget(&change.resource.kind, &change.resource.id)
        {
            let entry = derived.entry(rule).or_insert((0, budget));
            entry.0 += 1;
        } else {
            implicit += 1;
        }
    }

    let over: Vec<String> = derived
        .iter()
        .filter(|(_, (count, budget))| count > budget)
        .map(|(rule, (count, budget))| {
            format!("derivation `{rule}` would remove {count} resources, the cap is {budget}")
        })
        .collect();
    if !over.is_empty() {
        let mut all_refused = refused;
        for message in over {
            all_refused.insert(0, message);
        }
        all_refused.push("nothing was applied".to_string());
        return (Vec::new(), all_refused);
    }

    let declared_total = explicit + derived.values().map(|(count, _)| count).sum::<usize>();
    if implicit > policy.max_deletions {
        let mut all_refused = refused;
        all_refused.insert(
            0,
            format!(
                "plan would delete {implicit} undeclared resources ({declared_total} declared), the cap is {}; nothing was applied",
                policy.max_deletions
            ),
        );
        return (Vec::new(), all_refused);
    }

    (approved, refused)
}

/// Marks recorded derivations as owned (ADR-037).
///
/// A provider reports the marker it can see; a kind without one reports
/// `owned: false` even for a resource this fleet created. The record is the
/// core's evidence, so the core applies it before planning — where the provider
/// needs it to permit an update or a delete — and before reporting `unowned`.
fn mark_owned(record: &nod_domain::ownership::Ownership, observed: &mut [ObservedResource]) {
    for resource in observed {
        if record.owns(&resource.kind, &resource.id) {
            resource.owned = true;
        }
    }
}

/// Rejects a resource that is both derived and declared absent.
///
/// The two instructions contradict each other: the rule asks for the resource
/// on every run, the tombstone asks the provider to remove it. Failing here is
/// the only honest answer.
fn check_not_also_absent(
    absent: &[DesiredResource],
    derived: &[derive::Derived],
) -> Result<(), NodError> {
    for entry in derived {
        if absent
            .iter()
            .any(|want| want.kind == entry.resource.kind && want.id == entry.resource.id)
        {
            return Err(NodError::config(format!(
                "derivation `{}` produces {} {}, which the declaration also marks absent",
                entry.rule, entry.resource.kind, entry.resource.id
            )));
        }
    }
    Ok(())
}

/// Verifies that every declared absence is satisfiable.
///
/// A foreign resource cannot be deleted by this fleet, and a provider that
/// plans no deletion cannot carry the declaration out; both are configuration
/// errors that must fail before anything is applied. An entry whose resource is
/// already gone is satisfied and needs no change.
fn check_absent(
    absent: &[DesiredResource],
    observed: &[ObservedResource],
    changes: &[Change],
) -> Result<(), NodError> {
    for entry in absent {
        let Some(resource) = observed
            .iter()
            .find(|resource| resource.kind == entry.kind && resource.id == entry.id)
        else {
            continue;
        };
        if !resource.owned {
            return Err(NodError::config(format!(
                "declaration marks {} {} absent, but the fleet does not own it; refusing to delete a foreign resource",
                entry.kind, entry.id
            )));
        }
        let planned = changes.iter().any(|change| {
            change.kind == ChangeKind::Delete
                && change.resource.kind == entry.kind
                && change.resource.id == entry.id
        });
        if !planned {
            return Err(NodError::config(format!(
                "declaration marks {} {} absent, but the provider planned no deletion for it",
                entry.kind, entry.id
            )));
        }
    }
    Ok(())
}

/// Runs one reconcile cycle against one provider.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &Desired,
    record: &nod_domain::ownership::Ownership,
    sink: &dyn nod_domain::ownership::OwnershipSink,
    options: ReconcileOptions,
    policy: &Policy,
    env: &[String],
    timeout: Duration,
) -> Result<ReconcileReport, NodError> {
    execute_guarded(
        factory, command, settings, desired, record, sink, options, policy, env, timeout, None,
    )
    .await
}

/// Runs one reconcile cycle, optionally gated by plan/approval governance
/// before any write.
#[allow(clippy::too_many_arguments)]
pub async fn execute_guarded(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &Desired,
    record: &nod_domain::ownership::Ownership,
    sink: &dyn nod_domain::ownership::OwnershipSink,
    options: ReconcileOptions,
    policy: &Policy,
    env: &[String],
    timeout: Duration,
    guard: Option<&ReconcileGuard>,
) -> Result<ReconcileReport, NodError> {
    execute_guarded_with_observer(
        factory, command, settings, desired, record, sink, options, policy, env, timeout, guard,
        None,
    )
    .await
}

/// Runs one reconcile cycle with environment-file-backed credentials.
#[allow(clippy::too_many_arguments)]
pub async fn execute_with_env_files(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &Desired,
    record: &nod_domain::ownership::Ownership,
    sink: &dyn nod_domain::ownership::OwnershipSink,
    options: ReconcileOptions,
    policy: &Policy,
    env: &[String],
    env_files: &[PathBuf],
    timeout: Duration,
) -> Result<ReconcileReport, NodError> {
    execute_guarded_with_observer_and_env_files(
        factory, command, settings, desired, record, sink, options, policy, env, env_files,
        timeout, None, None,
    )
    .await
}

/// Runs one reconcile cycle and reports its provider-level steps to an
/// optional observer (used for operation progress events).
#[allow(clippy::too_many_arguments)]
pub async fn execute_guarded_with_observer(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &Desired,
    record: &nod_domain::ownership::Ownership,
    sink: &dyn nod_domain::ownership::OwnershipSink,
    options: ReconcileOptions,
    policy: &Policy,
    env: &[String],
    timeout: Duration,
    guard: Option<&ReconcileGuard>,
    observer: Option<ReconcileObserver<'_>>,
) -> Result<ReconcileReport, NodError> {
    execute_guarded_with_observer_and_env_files(
        factory,
        command,
        settings,
        desired,
        record,
        sink,
        options,
        policy,
        env,
        &[],
        timeout,
        guard,
        observer,
    )
    .await
}

/// Runs one reconcile cycle with environment files and an optional observer.
#[allow(clippy::too_many_arguments)]
pub async fn execute_guarded_with_observer_and_env_files(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &Desired,
    record: &nod_domain::ownership::Ownership,
    sink: &dyn nod_domain::ownership::OwnershipSink,
    options: ReconcileOptions,
    policy: &Policy,
    env: &[String],
    env_files: &[PathBuf],
    timeout: Duration,
    guard: Option<&ReconcileGuard>,
    observer: Option<ReconcileObserver<'_>>,
) -> Result<ReconcileReport, NodError> {
    let mut provider = factory.open(command, timeout, env, env_files).await?;
    let handshake = provider.handshake().clone();
    let handshake_detail = format!("provider {}", handshake.provider);
    notify_reconcile_observer(observer, "handshake", Some(handshake_detail.as_str()));
    validate_settings(&handshake.settings_schema, settings)?;
    validate_desired(&handshake, desired)?;

    notify_reconcile_observer(observer, "observe", None);
    let mut observed = provider.observe(settings).await?;
    check_kinds(&handshake, &observed.resources, &[])?;

    // An earlier attempt records what it is about to create before the provider
    // is asked to create it. If it died in between, that intent is still here:
    // settle it against what the provider reports now and persist the answer, so
    // the next run does not ask the same question again. A create the provider
    // does not report never happened - keeping it would claim a resource that is
    // not ours.
    let integration = if record.integration.is_empty() {
        handshake.provider.clone()
    } else {
        record.integration.clone()
    };
    let mut record = record.clone();
    if record.integration.is_empty() {
        record.integration = integration.clone();
    }
    if !record.pending.is_empty() {
        record.resolve_pending(|kind, id| {
            observed
                .resources
                .iter()
                .any(|resource| resource.kind == kind && resource.id == id)
        });
        if options.apply {
            sink.persist(&record)?;
        }
    }

    // A kind without a marker reports `owned: false` even for a resource this
    // fleet created. The record is the core's evidence, and it applies before
    // planning so the provider sees the resource as owned (ADR-037).
    mark_owned(&record, &mut observed.resources);
    let mut conditions = Vec::new();
    merge_conditions(&mut conditions, &observed.conditions);
    // A derivation reads a successful observation. A source or attribute that
    // is missing is a configuration error, never an empty set (ADR-036).
    let derived = derive::expand(&desired.derive, &observed.resources, &desired.resources)?;
    validate_derived(&handshake, desired, &derived)?;
    check_not_also_absent(&desired.absent, &derived)?;
    let mut effective = desired.resources.clone();
    effective.extend(derived.iter().map(|entry| entry.resource.clone()));

    notify_reconcile_observer(observer, "plan", None);
    let plan = provider
        .plan(settings, &effective, &observed.resources)
        .await?;
    check_kinds(&handshake, &[], &plan.changes)?;
    merge_conditions(&mut conditions, &plan.conditions);
    let changed_before: Vec<(String, String)> = plan
        .changes
        .iter()
        .map(|change| (change.resource.kind.clone(), change.resource.id.clone()))
        .collect();

    let declared = declared(desired, &record);
    check_absent(&desired.absent, &observed.resources, &plan.changes)?;
    let (mut approved, refused) = approve_declared(&handshake, &plan.changes, policy, &declared);
    annotate_expected(&mut approved, &observed.resources);

    let plan_digest = IntegrationPlanDigest::from_changes(&integration, &plan.changes);
    let plan_hash = plan_digest.hash();
    if options.apply {
        if let Some(guard) = guard {
            if let Some(audit) = &guard.audit_store {
                audit.preflight().await?;
            }
            enforce_destructive(DestructiveCheck {
                capability: CapabilityId::IntegrationApply.as_str().to_string(),
                permit: guard.permit.clone(),
                approvers: guard.approvers.clone(),
                computed_plan_hash: Some(plan_hash.clone()),
                provided_plan_hash: guard.provided_plan_hash.clone(),
                approval_id: guard.approval_id.clone(),
                approval_assertion: None,
                plan_supported: true,
                now: guard.now,
                approvals: guard.approvals.clone(),
            })
            .await
            .map_err(NodError::from)?;
        }
    }

    let mut applied = 0;
    let mut failed = Vec::new();
    let mut failed_resources: Vec<(String, String)> = Vec::new();
    let mut succeeded: Vec<Change> = Vec::new();
    if options.apply {
        let apply_detail = format!("{} change(s)", approved.len());
        notify_reconcile_observer(observer, "apply", Some(apply_detail.as_str()));
    }
    if options.apply && !approved.is_empty() {
        // Write-ahead: the intent reaches the disk before the provider performs
        // it, so a crash in between leaves evidence instead of a resource nobody
        // claims. A failed persist aborts the run - a write the record does not
        // back is worse than no write.
        let creates: Vec<nod_domain::ownership::OwnedId> = approved
            .iter()
            .filter(|change| change.kind == ChangeKind::Create)
            .map(|change| {
                nod_domain::ownership::OwnedId::new(&change.resource.kind, &change.resource.id)
            })
            .collect();
        if !creates.is_empty() {
            let mut write_ahead = record.clone();
            if write_ahead.integration.is_empty() {
                write_ahead.integration = integration.clone();
            }
            write_ahead.mark_pending(&creates);
            sink.persist(&write_ahead)?;
        }

        let result = provider.apply(settings, &approved).await?;
        merge_conditions(&mut conditions, &result.conditions);

        // A change counts as applied only when the provider reports it as ok.
        // A change with no result at all is unproven, and unproven is not done.
        for change in &approved {
            let id = &change.resource.id;
            let key = (change.resource.kind.clone(), id.clone());
            match result
                .applied
                .iter()
                .find(|entry| entry.kind == change.resource.kind && &entry.id == id)
            {
                Some(entry) if entry.ok => succeeded.push(change.clone()),
                Some(entry) => {
                    failed.push(format!("{id}: {}", describe_failure(entry)));
                    failed_resources.push(key);
                }
                None => {
                    failed.push(format!("{id}: the provider reported no result"));
                    failed_resources.push(key);
                }
            }
        }
        applied = succeeded.len();
    }

    // The record is the next run's budget and this fleet's ownership evidence, so
    // it holds what exists: the declared set minus every change that failed. A
    // failed create is not evidence of ownership, and recording it would let a
    // later run claim a foreign resource that happens to carry the id.
    let mut ownership = nod_domain::ownership::Ownership {
        integration: integration.clone(),
        // Evidence outlives the run that produced it: carry creations and
        // adoptions over, and let `prune` drop only what the provider no longer
        // reports (ADR-037, ADR-040).
        created: record.created.clone(),
        adopted: record.adopted.clone(),
        ..Default::default()
    };
    for entry in &derived {
        if failed_resources
            .iter()
            .any(|(kind, id)| kind == &entry.resource.kind && id == &entry.resource.id)
        {
            continue;
        }
        ownership.rules.entry(entry.rule.clone()).or_default().push(
            nod_domain::ownership::OwnedId {
                kind: entry.resource.kind.clone(),
                id: entry.resource.id.clone(),
            },
        );
    }

    // A create proves ownership even without a rule: a marker-less kind cannot
    // carry that proof itself (ADR-037). An update is no evidence — it touched a
    // resource the fleet already owned.
    let created: Vec<nod_domain::ownership::OwnedId> = succeeded
        .iter()
        .filter(|change| change.kind == ChangeKind::Create)
        .map(|change| {
            nod_domain::ownership::OwnedId::new(&change.resource.kind, &change.resource.id)
        })
        .collect();
    for entry in &created {
        let derived_entry = derived.iter().any(|candidate| {
            candidate.resource.kind == entry.kind && candidate.resource.id == entry.id
        });
        if !derived_entry {
            ownership.learn(&entry.kind, &entry.id);
        }
    }

    // Verification is a second observation, never "the API said 200". It is
    // also the only place that sees the provider's own id for a created
    // resource, which the recorded undo needs.
    let mut after = provider.observe(settings).await?;
    mark_owned(&ownership, &mut after.resources);
    merge_conditions(&mut conditions, &after.conditions);

    // A rule that disappeared keeps its entries while the provider still reports
    // the resource: dropping them would make its orphans foreign and therefore
    // undeletable, which is the one state no operator can repair (ADR-037 §3).
    for (rule, known) in &record.rules {
        if desired.derive.iter().any(|current| &current.id == rule) {
            continue;
        }
        let kept: Vec<_> = known
            .iter()
            .filter(|entry| {
                after
                    .resources
                    .iter()
                    .any(|resource| resource.kind == entry.kind && resource.id == entry.id)
            })
            .cloned()
            .collect();
        if !kept.is_empty() {
            ownership.rules.insert(rule.clone(), kept);
        }
    }

    // The ledger follows reality in one direction only: what the provider no
    // longer reports is not owned any more. A create from this run stays even
    // before the API lists it — pruning it would make the resource foreign.
    ownership.prune(
        |kind, id| {
            after
                .resources
                .iter()
                .any(|resource| resource.kind == kind && resource.id == id)
        },
        &created,
    );

    // The record is complete: everything this run created, every rule it
    // derives, and nothing it failed to create. Persist it here - the report is
    // downstream of this write, not the other way round.
    if options.apply {
        sink.persist(&ownership)?;
    }

    let inverse = if succeeded.is_empty() {
        Vec::new()
    } else {
        nod_domain::provider::invert(&succeeded, &observed.resources, &after.resources)
    };

    // Verification is the provider's own plan against the post-activation
    // observation, not an attribute comparison in the core: a seed's profile is
    // history, and only the provider knows what its declaration enforces.
    notify_reconcile_observer(observer, "verify", None);
    let after_plan = provider
        .plan(settings, &effective, &after.resources)
        .await?;
    let verified = effective
        .iter()
        .filter(|want| {
            !after_plan
                .changes
                .iter()
                .any(|change| change.resource.kind == want.kind && change.resource.id == want.id)
        })
        .count();

    let declared_deletions = plan
        .changes
        .iter()
        .filter(|change| {
            change.kind == ChangeKind::Delete
                && declared.authorizes(&change.resource.kind, &change.resource.id)
        })
        .count();
    let implicit_deletions = plan
        .changes
        .iter()
        .filter(|change| {
            change.kind == ChangeKind::Delete
                && !declared.authorizes(&change.resource.kind, &change.resource.id)
        })
        .count();

    Ok(ReconcileReport {
        integration,
        version: handshake.version.clone(),
        observed: observed.resources.len(),
        unowned: nod_domain::adoption::unowned(&observed.resources, &effective, &changed_before),
        desired: effective.len(),
        derived: derived.len(),
        derived_resources: derived.clone(),
        ownership,
        planned: plan.changes.len(),
        approved,
        refused,
        applied,
        failed,
        verified,
        declared_deletions,
        implicit_deletions,
        conditions,
        inverse,
        planned_changes: plan.changes.clone(),
        plan_hash,
    })
}

/// Reports one provider step to an optional observer.
fn notify_reconcile_observer(
    observer: Option<ReconcileObserver<'_>>,
    step: &str,
    message: Option<&str>,
) {
    if let Some(observer) = observer {
        observer(step, message);
    }
}

/// Annotates Update/Delete changes with the observed state the core saw.
///
/// Create has no expected state. Providers check `expected` before mutating and
/// report a per-change `conflict` error when the resource changed.
pub fn annotate_expected(changes: &mut [Change], observed: &[ObservedResource]) {
    for change in changes {
        change.expected = match change.kind {
            ChangeKind::Create => None,
            ChangeKind::Update | ChangeKind::Delete => observed
                .iter()
                .find(|resource| {
                    resource.kind == change.resource.kind && resource.id == change.resource.id
                })
                .cloned(),
        };
    }
}

/// Rejects a provider that reports outside its declared kinds.
///
/// An empty kinds list means the provider is open (like the HTTP provider);
/// a non-empty list is a promise, and the core is the one place that can check
/// it.
pub fn check_kinds(
    handshake: &Handshake,
    observed: &[ObservedResource],
    changes: &[Change],
) -> Result<(), NodError> {
    if handshake.kinds.is_empty() {
        return Ok(());
    }
    let declared = |kind: &str| handshake.kinds.iter().any(|entry| entry.id == kind);
    let declared_ids = handshake
        .kinds
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    for resource in observed {
        if !declared(&resource.kind) {
            return Err(NodError::provider(format!(
                "provider {} declared kinds [{}] but observed kind `{}` (resource `{}`)",
                handshake.provider, declared_ids, resource.kind, resource.id
            )));
        }
    }
    for change in changes {
        if !declared(&change.resource.kind) {
            return Err(NodError::provider(format!(
                "provider {} declared kinds [{}] but proposed kind `{}` (resource `{}`)",
                handshake.provider, declared_ids, change.resource.kind, change.resource.id
            )));
        }
    }
    Ok(())
}

/// Renders one provider-reported failure with its classification when given.
pub(crate) fn describe_failure(entry: &AppliedChange) -> String {
    match &entry.error {
        Some(error) if !error.message.is_empty() => format!("{}: {}", error.kind, error.message),
        Some(error) => error.kind.clone(),
        None if !entry.message.is_empty() => entry.message.clone(),
        None => "apply failed".to_string(),
    }
}

/// What a rollback run produced.
#[derive(Debug, Clone)]
pub struct RollbackReport {
    /// Integration name (declaration key, or the adapter name for an ad-hoc run).
    pub integration: String,
    /// Provider implementation version.
    pub version: String,
    /// Changes restored.
    pub restored: usize,
    /// Refusals, when the world moved since the apply.
    pub refused: Vec<String>,
    /// Changes the provider could not restore, classified when it said why.
    pub failed: Vec<String>,
}

/// Applies the inverse of a recorded plan.
///
/// A rollback refuses rather than overwrites: if a resource changed, vanished
/// or reappeared since the apply, undoing blindly would destroy someone else's
/// work. The refusal names the resource, so an operator can decide.
pub async fn rollback(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    plan: &nod_domain::provider::RollbackPlan,
    policy: &Policy,
    env: &[String],
    timeout: Duration,
) -> Result<RollbackReport, NodError> {
    rollback_with_env_files(factory, command, settings, plan, policy, env, &[], timeout).await
}

/// Applies the inverse of a recorded plan with environment-file credentials.
#[allow(clippy::too_many_arguments)]
pub async fn rollback_with_env_files(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    plan: &nod_domain::provider::RollbackPlan,
    policy: &Policy,
    env: &[String],
    env_files: &[PathBuf],
    timeout: Duration,
) -> Result<RollbackReport, NodError> {
    use nod_domain::provider::matches_expected;

    let mut provider = factory.open(command, timeout, env, env_files).await?;
    let handshake = provider.handshake().clone();
    let integration = if plan.integration.is_empty() {
        handshake.provider.clone()
    } else {
        plan.integration.clone()
    };
    validate_settings(&handshake.settings_schema, settings)?;
    let observed = provider.observe(settings).await?;

    let mut refused = Vec::new();
    for entry in &plan.changes {
        let id = &entry.change.resource.id;
        let current = observed
            .resources
            .iter()
            .find(|resource| resource.kind == entry.change.resource.kind && &resource.id == id);
        match (&entry.expected, current) {
            (Some(expected), Some(current)) if matches_expected(current, expected) => {}
            (Some(_), Some(_)) => refused.push(format!("{id}: changed since the apply")),
            (Some(_), None) => refused.push(format!("{id}: gone since the apply")),
            (None, Some(_)) => refused.push(format!("{id}: exists again since the apply")),
            (None, None) => {}
        }
    }

    if !refused.is_empty() {
        return Ok(RollbackReport {
            integration: integration.clone(),
            version: handshake.version.clone(),
            restored: 0,
            refused,
            failed: Vec::new(),
        });
    }

    let mut changes: Vec<Change> = plan
        .changes
        .iter()
        .map(|entry| entry.change.clone())
        .collect();
    annotate_expected(&mut changes, &observed.resources);
    // A rollback is operator-initiated and undoes a recorded plan, so the
    // per-run deletion cap does not apply. The protect list still does: a name
    // we never delete is not deleted by a rollback either.
    let relaxed = Policy {
        protect: policy.protect.clone(),
        max_deletions: usize::MAX,
    };
    let (approved, refused) = approve(&handshake, &changes, &relaxed);
    if !refused.is_empty() {
        return Ok(RollbackReport {
            integration: integration.clone(),
            version: handshake.version.clone(),
            restored: 0,
            refused,
            failed: Vec::new(),
        });
    }

    let applied = provider.apply(settings, &approved).await?;

    // An undo that did not happen must never look like one that did: the plan
    // stays on disk until every recorded change is restored.
    let mut restored = 0;
    let mut failed = Vec::new();
    for change in &approved {
        let id = &change.resource.id;
        match applied
            .applied
            .iter()
            .find(|entry| entry.kind == change.resource.kind && &entry.id == id)
        {
            Some(entry) if entry.ok => restored += 1,
            Some(entry) => failed.push(format!("{id}: {}", describe_failure(entry))),
            None => failed.push(format!("{id}: the provider reported no result")),
        }
    }

    Ok(RollbackReport {
        integration,
        version: handshake.version.clone(),
        restored,
        refused: Vec::new(),
        failed,
    })
}

/// A parsed declaration: what must exist and what must not.
pub use nod_domain::desired::{parse as parse_desired, Desired};

/// The deletions this declaration authorizes, explicit and derived.
fn declared(desired: &Desired, record: &nod_domain::ownership::Ownership) -> Declared {
    Declared {
        entries: desired.absent.clone(),
        derived: desired
            .derive
            .iter()
            .map(|rule| DerivedBudget {
                rule: rule.id.clone(),
                ids: record.rule(&rule.id).to_vec(),
                max_deletions: rule.max_deletions,
            })
            .collect(),
    }
}

/// The deletions a declaration authorizes.
#[derive(Debug, Clone, Default)]
pub struct Declared {
    /// Explicit tombstones.
    entries: Vec<DesiredResource>,
    /// What each rule produced last time, and how many of those it may remove.
    derived: Vec<DerivedBudget>,
}

/// One rule's derived set and its removal budget.
#[derive(Debug, Clone)]
struct DerivedBudget {
    rule: String,
    ids: Vec<nod_domain::ownership::OwnedId>,
    max_deletions: usize,
}

impl Declared {
    /// Whether `kind`/`id` is an explicit tombstone.
    fn is_explicit(&self, kind: &str, id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.kind == kind && entry.id == id)
    }

    /// The rule that produced `kind`/`id` last time, with its budget.
    fn derived_budget(&self, kind: &str, id: &str) -> Option<(&str, usize)> {
        self.derived
            .iter()
            .find(|budget| {
                budget
                    .ids
                    .iter()
                    .any(|known| known.kind == kind && known.id == id)
            })
            .map(|budget| (budget.rule.as_str(), budget.max_deletions))
    }

    /// Whether the declaration authorizes this deletion, explicitly or by rule.
    fn authorizes(&self, kind: &str, id: &str) -> bool {
        self.is_explicit(kind, id) || self.derived_budget(kind, id).is_some()
    }
}

/// Reports the observed resources that the declaration no longer contains.
pub fn missing_from_desired(
    desired: &[DesiredResource],
    observed: &[ObservedResource],
) -> Vec<ObservedResource> {
    observed
        .iter()
        .filter(|resource| {
            !desired
                .iter()
                .any(|want| want.kind == resource.kind && want.id == resource.id)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::provider::{
        AppliedChange, DesiredResource, ObservedResource, OwnershipMode, ProviderError,
    };

    fn handshake(ownership: OwnershipMode) -> Handshake {
        Handshake {
            provider: "fake".to_string(),
            version: "0.1.0".to_string(),
            protocol: 2,
            kinds: Vec::new(),
            operations: Vec::new(),
            required_permissions: Vec::new(),
            ownership,
            settings_schema: serde_json::json!({}),
        }
    }

    fn change(kind: ChangeKind, owned: bool, destructive: bool) -> Change {
        change_named(kind, "web1", owned, destructive)
    }

    fn change_named(kind: ChangeKind, id: &str, owned: bool, destructive: bool) -> Change {
        Change {
            kind,
            owned,
            destructive,
            resource: DesiredResource {
                kind: "dns.record".to_string(),
                id: id.to_string(),
                attributes: serde_json::json!({}),
            },
            expected: None,
        }
    }

    /// Strict default: no pattern, no deletion allowed.
    fn strict() -> Policy {
        Policy::default()
    }

    fn allows(max_deletions: usize, protect: &[&str]) -> Policy {
        Policy {
            protect: protect.iter().map(|entry| entry.to_string()).collect(),
            max_deletions,
        }
    }

    #[test]
    fn a_read_only_provider_changes_nothing() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::None),
            &[change(ChangeKind::Create, true, false)],
            &allows(1, &[]),
        );
        assert!(approved.is_empty());
        assert_eq!(refused.len(), 1);
    }

    #[test]
    fn a_destructive_change_on_an_unowned_resource_is_refused() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change(ChangeKind::Delete, false, true)],
            &allows(1, &[]),
        );
        assert!(approved.is_empty());
        assert!(refused[0].contains("unowned"));
    }

    #[test]
    fn an_update_of_an_unowned_resource_is_refused() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change(ChangeKind::Update, false, false)],
            &allows(0, &[]),
        );
        assert!(approved.is_empty());
        assert!(refused[0].contains("unowned"), "{}", refused[0]);
    }

    #[test]
    fn a_delete_counts_as_destructive_even_if_the_provider_says_otherwise() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change(ChangeKind::Delete, false, false)],
            &allows(1, &[]),
        );
        assert!(approved.is_empty());
        assert_eq!(refused.len(), 1);
    }

    #[test]
    fn an_owned_create_is_approved() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change(ChangeKind::Create, true, false)],
            &strict(),
        );
        assert_eq!(approved.len(), 1);
        assert!(refused.is_empty());
    }

    #[test]
    fn an_owned_delete_is_refused_by_default() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change(ChangeKind::Delete, true, true)],
            &strict(),
        );
        assert!(approved.is_empty());
        assert!(refused[0].contains("cap is 0"), "{}", refused[0]);
    }

    #[test]
    fn an_owned_delete_within_the_cap_is_approved() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change(ChangeKind::Delete, true, true)],
            &allows(1, &[]),
        );
        assert_eq!(approved.len(), 1);
        assert!(refused.is_empty());
    }

    #[test]
    fn a_protected_owned_resource_is_never_deleted() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change_named(
                ChangeKind::Delete,
                "A:example.com",
                true,
                true,
            )],
            &allows(10, &["*:example.com"]),
        );
        assert!(approved.is_empty());
        assert!(refused[0].contains("protected"), "{}", refused[0]);
    }

    #[test]
    fn a_protected_resource_may_still_be_updated() {
        let (approved, refused) = approve(
            &handshake(OwnershipMode::Marker),
            &[change_named(
                ChangeKind::Update,
                "A:example.com",
                true,
                false,
            )],
            &allows(0, &["*:example.com"]),
        );
        assert_eq!(approved.len(), 1);
        assert!(refused.is_empty());
    }

    #[test]
    fn a_plan_over_the_cap_is_refused_as_a_whole() {
        let changes: Vec<Change> = (0..3)
            .map(|index| {
                change_named(
                    ChangeKind::Delete,
                    &format!("TXT:old{index}.example.com"),
                    true,
                    true,
                )
            })
            .chain(std::iter::once(change(ChangeKind::Create, true, false)))
            .collect();

        let (approved, refused) =
            approve(&handshake(OwnershipMode::Marker), &changes, &allows(1, &[]));
        assert!(approved.is_empty(), "a refused plan must apply nothing");
        assert!(refused[0].contains("would delete 3"), "{}", refused[0]);
        assert!(refused
            .iter()
            .any(|reason| reason.contains("nothing was applied")));
    }

    #[test]
    fn a_plan_exactly_at_the_cap_passes() {
        let changes = vec![
            change_named(ChangeKind::Delete, "TXT:a.example.com", true, true),
            change_named(ChangeKind::Delete, "TXT:b.example.com", true, true),
        ];
        let (approved, refused) =
            approve(&handshake(OwnershipMode::Marker), &changes, &allows(2, &[]));
        assert_eq!(approved.len(), 2);
        assert!(refused.is_empty());
    }

    fn derived_declared(rule: &str, kind: &str, id: &str, max_deletions: usize) -> Declared {
        Declared {
            entries: Vec::new(),
            derived: vec![DerivedBudget {
                rule: rule.to_string(),
                ids: vec![nod_domain::ownership::OwnedId {
                    kind: kind.to_string(),
                    id: id.to_string(),
                }],
                max_deletions,
            }],
        }
    }

    #[test]
    fn an_adopted_resource_is_marked_owned_before_planning() {
        let mut record = nod_domain::ownership::Ownership::default();
        record.adopt("authentik.application", "bazarr");
        let mut observed = vec![ObservedResource {
            kind: "authentik.application".to_string(),
            id: "bazarr".to_string(),
            attributes: serde_json::json!({}),
            owned: false,
        }];

        mark_owned(&record, &mut observed);

        assert!(observed[0].owned, "the record is the evidence (ADR-040)");
    }

    #[test]
    fn a_derived_deletion_within_its_budget_is_approved() {
        let changes = vec![change_named(ChangeKind::Delete, "old", true, true)];
        let (approved, refused) = approve_declared(
            &handshake(OwnershipMode::Marker),
            &changes,
            &allows(0, &[]),
            &derived_declared("per-member", "dns.record", "old", 1),
        );
        assert_eq!(approved.len(), 1);
        assert!(refused.is_empty());
    }

    #[test]
    fn a_derived_deletion_over_its_budget_refuses_the_plan() {
        let changes = vec![change_named(ChangeKind::Delete, "old", true, true)];
        let (approved, refused) = approve_declared(
            &handshake(OwnershipMode::Marker),
            &changes,
            &allows(0, &[]),
            &derived_declared("per-member", "dns.record", "old", 0),
        );
        assert!(approved.is_empty(), "a refused plan must apply nothing");
        assert!(
            refused[0].contains("derivation `per-member`"),
            "{}",
            refused[0]
        );
    }

    #[test]
    fn a_delete_outside_the_derived_set_still_uses_the_global_cap() {
        let changes = vec![change_named(ChangeKind::Delete, "other", true, true)];
        let (approved, refused) = approve_declared(
            &handshake(OwnershipMode::Marker),
            &changes,
            &allows(0, &[]),
            &derived_declared("per-member", "dns.record", "old", 1),
        );
        assert!(approved.is_empty());
        assert!(
            refused[0].contains("undeclared resources"),
            "{}",
            refused[0]
        );
    }

    #[test]
    fn the_declaration_builds_its_derived_budget_from_the_record() {
        let desired = Desired {
            resources: Vec::new(),
            absent: Vec::new(),
            derive: vec![derive::DeriveRule {
                id: "per-member".to_string(),
                from: derive::Source {
                    kind: "authentik.group".to_string(),
                    id: "ai".to_string(),
                    attribute: "users".to_string(),
                },
                template: derive::Template {
                    kind: "dns.record".to_string(),
                    id: "{member}".to_string(),
                    attributes: serde_json::json!({}),
                },
                max_deletions: 1,
            }],
        };
        let mut record = nod_domain::ownership::Ownership::default();
        record.rules.insert(
            "per-member".to_string(),
            vec![nod_domain::ownership::OwnedId {
                kind: "dns.record".to_string(),
                id: "old".to_string(),
            }],
        );

        let declared = super::declared(&desired, &record);
        assert!(!declared.is_explicit("dns.record", "old"));
        assert_eq!(
            declared.derived_budget("dns.record", "old"),
            Some(("per-member", 1))
        );
    }

    fn declared(entries: &[(&str, &str)]) -> Declared {
        Declared {
            entries: entries
                .iter()
                .map(|(kind, id)| DesiredResource {
                    kind: (*kind).to_string(),
                    id: (*id).to_string(),
                    attributes: serde_json::json!({}),
                })
                .collect(),
            derived: Vec::new(),
        }
    }

    fn observed_owned(id: &str) -> ObservedResource {
        ObservedResource {
            kind: "dns.record".to_string(),
            id: id.to_string(),
            attributes: serde_json::json!({}),
            owned: true,
        }
    }

    #[test]
    fn a_declared_deletion_does_not_consume_the_cap() {
        let changes = vec![change_named(ChangeKind::Delete, "old", true, true)];
        let (approved, refused) = approve_declared(
            &handshake(OwnershipMode::Marker),
            &changes,
            &allows(0, &[]),
            &declared(&[("dns.record", "old")]),
        );
        assert_eq!(approved.len(), 1);
        assert!(refused.is_empty());
    }

    #[test]
    fn an_implicit_deletion_over_the_cap_refuses_the_whole_plan() {
        let changes = vec![
            change_named(ChangeKind::Delete, "old", true, true),
            change_named(ChangeKind::Delete, "retired", true, true),
            change(ChangeKind::Create, true, false),
        ];
        let (approved, refused) = approve_declared(
            &handshake(OwnershipMode::Marker),
            &changes,
            &allows(0, &[]),
            &declared(&[("dns.record", "retired")]),
        );
        assert!(approved.is_empty(), "a refused plan must apply nothing");
        assert!(refused[0].contains("1 undeclared"), "{}", refused[0]);
        assert!(refused[0].contains("1 declared"), "{}", refused[0]);
    }

    #[test]
    fn a_declared_deletion_of_a_protected_resource_is_still_refused() {
        let changes = vec![change_named(
            ChangeKind::Delete,
            "TXT:a.example.com",
            true,
            true,
        )];
        let (approved, refused) = approve_declared(
            &handshake(OwnershipMode::Marker),
            &changes,
            &allows(0, &["TXT:a.example.com"]),
            &declared(&[("dns.record", "TXT:a.example.com")]),
        );
        assert!(approved.is_empty());
        assert!(refused[0].contains("protected"), "{}", refused[0]);
    }

    #[test]
    fn an_absent_entry_for_a_foreign_resource_is_an_error() {
        let mut foreign = observed_owned("old");
        foreign.owned = false;
        let error = check_absent(&declared(&[("dns.record", "old")]).entries, &[foreign], &[])
            .expect_err("a foreign resource cannot be declared absent");
        assert!(error.to_string().contains("does not own"), "{error}");
    }

    #[test]
    fn an_absent_entry_without_a_planned_deletion_is_an_error() {
        let error = check_absent(
            &declared(&[("dns.record", "old")]).entries,
            &[observed_owned("old")],
            &[],
        )
        .expect_err("a declaration the provider cannot carry out must fail");
        assert!(error.to_string().contains("planned no deletion"), "{error}");
    }

    #[test]
    fn an_absent_entry_that_is_already_gone_is_satisfied() {
        assert!(check_absent(&declared(&[("dns.record", "old")]).entries, &[], &[]).is_ok());
    }

    #[test]
    fn a_declared_deletion_the_integration_planned_is_accepted() {
        let changes = vec![change_named(ChangeKind::Delete, "old", true, true)];
        assert!(check_absent(
            &declared(&[("dns.record", "old")]).entries,
            &[observed_owned("old")],
            &changes,
        )
        .is_ok());
    }

    #[test]
    fn a_provider_that_reports_outside_its_declared_kinds_is_rejected() {
        let mut handshake = handshake(OwnershipMode::Marker);
        handshake.kinds = vec![nod_domain::provider::KindDescriptor {
            id: "dns.record".to_string(),
            description: String::new(),
            attributes_schema: serde_json::json!({}),
        }];
        let observed = vec![ObservedResource {
            kind: "mail.mailbox".to_string(),
            id: "inbox".to_string(),
            attributes: serde_json::json!({}),
            owned: true,
        }];

        let error = check_kinds(&handshake, &observed, &[])
            .expect_err("an undeclared kind must be a protocol violation");
        assert!(error.to_string().contains("mail.mailbox"), "{error}");
    }

    #[test]
    fn an_empty_kinds_list_is_not_enforced() {
        let handshake = handshake(OwnershipMode::Marker);
        assert!(handshake.kinds.is_empty());
        let observed = vec![ObservedResource {
            kind: "anything".to_string(),
            id: "x".to_string(),
            attributes: serde_json::json!({}),
            owned: true,
        }];
        check_kinds(&handshake, &observed, &[]).unwrap();
    }

    #[test]
    fn a_change_outside_the_declared_kinds_is_rejected() {
        let mut handshake = handshake(OwnershipMode::Marker);
        handshake.kinds = vec![nod_domain::provider::KindDescriptor {
            id: "dns.record".to_string(),
            description: String::new(),
            attributes_schema: serde_json::json!({}),
        }];
        let mut proposal = change(ChangeKind::Create, true, false);
        proposal.resource.kind = "mail.mailbox".to_string();

        let error = check_kinds(&handshake, &[], &[proposal])
            .expect_err("a proposed undeclared kind must be a protocol violation");
        assert!(error.to_string().contains("proposed kind"), "{error}");
    }

    #[test]
    fn a_failure_is_described_by_its_class_and_message() {
        let entry = AppliedChange {
            kind: "dns.record".to_string(),
            id: "web1".to_string(),
            ok: false,
            message: "legacy text".to_string(),
            error: Some(ProviderError {
                kind: "auth".to_string(),
                message: "token expired".to_string(),
                retry_after_secs: None,
            }),
        };
        assert_eq!(describe_failure(&entry), "auth: token expired");
    }

    #[test]
    fn an_unclassified_failure_falls_back_to_its_message() {
        let legacy = AppliedChange {
            kind: "dns.record".to_string(),
            id: "web1".to_string(),
            ok: false,
            message: "quota exceeded".to_string(),
            error: None,
        };
        assert_eq!(describe_failure(&legacy), "quota exceeded");

        let bare = AppliedChange {
            kind: "dns.record".to_string(),
            id: "web1".to_string(),
            ok: false,
            message: String::new(),
            error: None,
        };
        assert_eq!(describe_failure(&bare), "apply failed");
    }

    #[test]
    fn expected_state_is_annotated_from_the_observation_for_mutations_only() {
        let observed = vec![ObservedResource {
            kind: "dns.record".to_string(),
            id: "a".to_string(),
            attributes: serde_json::json!({ "content": "old" }),
            owned: true,
        }];
        let mut changes = vec![
            change_named(ChangeKind::Create, "new", true, false),
            change_named(ChangeKind::Update, "a", true, false),
            change_named(ChangeKind::Delete, "a", true, true),
        ];
        annotate_expected(&mut changes, &observed);
        assert!(changes[0].expected.is_none());
        assert_eq!(
            changes[1].expected.as_ref().unwrap().attributes["content"],
            serde_json::json!("old")
        );
        assert_eq!(
            changes[2].expected.as_ref().unwrap().attributes["content"],
            serde_json::json!("old")
        );
    }

    #[test]
    fn desired_state_accepts_a_bare_array_and_an_object() {
        let array = r#"[{"kind":"dns.record","id":"a"}]"#;
        let object = r#"{"resources":[{"kind":"dns.record","id":"a"}]}"#;
        assert_eq!(parse_desired(array).unwrap().resources.len(), 1);
        assert_eq!(parse_desired(object).unwrap().resources.len(), 1);
        assert!(parse_desired("{}").is_err());
    }

    #[test]
    fn desired_state_carries_the_absent_list() {
        let raw = r#"{"resources":[{"kind":"dns.record","id":"a"}],"absent":[{"kind":"dns.record","id":"old"}]}"#;
        let desired = parse_desired(raw).unwrap();
        assert_eq!(desired.resources.len(), 1);
        assert_eq!(desired.absent.len(), 1);
        assert_eq!(desired.absent[0].id, "old");
        assert!(parse_desired(r#"{"resources":[],"absent":{}}"#).is_err());
    }

    #[test]
    fn derive_requires_schema_two_and_a_known_schema() {
        let valid = r#"{"schema":2,"resources":[],"derive":[{"id":"r","from":{"kind":"k","id":"i","attribute":"a"},"template":{"kind":"t","id":"{member}"}}]}"#;
        assert_eq!(parse_desired(valid).unwrap().derive.len(), 1);

        let without_schema = r#"{"resources":[],"derive":[{"id":"r","from":{"kind":"k","id":"i","attribute":"a"},"template":{"kind":"t","id":"{member}"}}]}"#;
        assert!(
            parse_desired(without_schema).is_err(),
            "derive requires schema 2"
        );

        assert!(
            parse_desired(r#"{"schema":3,"resources":[]}"#).is_err(),
            "a schema this core does not know must be refused"
        );
    }
}
