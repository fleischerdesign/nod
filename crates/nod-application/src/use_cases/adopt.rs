//! `nod integration adopt`: take ownership of resources that already match the
//! declaration (ADR-032).
//!
//! The core decides eligibility; the provider only writes its own marker. A
//! dry run is the default, and a conflicting resource is never taken over
//! without naming it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::desired_validation::validate_desired;
use crate::provider_settings::validate_settings;
use crate::use_cases::reconcile::{check_kinds, describe_failure};
use nod_domain::adoption::{decide, Decision};
use nod_domain::desired::Desired;
use nod_domain::errors::NodError;
use nod_domain::ports::integration_runtime::ProviderFactoryPort;
use nod_domain::provider::{AdoptResponse, DesiredResource, OwnershipMode};

/// What an adoption run should do.
#[derive(Debug, Clone, Default)]
pub struct AdoptOptions {
    /// Write the marker; without it the run only reports.
    pub apply: bool,
    /// Resources that differ from the declaration but may be taken over.
    pub force: Vec<String>,
}

/// What one adoption run produced.
#[derive(Debug, Clone, Default)]
pub struct AdoptReport {
    /// Integration name (declaration key, or the adapter name for an ad-hoc run).
    pub integration: String,
    /// Provider implementation version.
    pub version: String,
    /// Resources the provider reported.
    pub observed: usize,
    /// Declared resources that match but do not carry the marker.
    pub unowned: usize,
    /// Resources this run may stamp.
    pub eligible: usize,
    /// Declared resources that differ and were not forced, with their diff.
    pub conflicts: Vec<(String, Vec<String>)>,
    /// Already-owned or undeclared resources, left alone.
    pub skipped: usize,
    /// Resources the provider confirmed as stamped.
    pub adopted: usize,
    /// The adopted resources, as `(kind, id)`, for the ownership record.
    pub adopted_resources: Vec<(String, String)>,
    /// Resources the provider could not stamp, with its classification.
    pub failed: Vec<String>,
}

/// Runs one adoption pass against one provider.
pub async fn execute(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &[DesiredResource],
    options: AdoptOptions,
    env: &[String],
    timeout: Duration,
) -> Result<AdoptReport, NodError> {
    execute_with_env_files(
        factory,
        command,
        settings,
        desired,
        options,
        env,
        &[],
        timeout,
    )
    .await
}

/// Runs one adoption pass with environment-file-backed credentials.
#[allow(clippy::too_many_arguments)]
pub async fn execute_with_env_files(
    factory: &dyn ProviderFactoryPort,
    command: &Path,
    settings: &serde_json::Value,
    desired: &[DesiredResource],
    options: AdoptOptions,
    env: &[String],
    env_files: &[PathBuf],
    timeout: Duration,
) -> Result<AdoptReport, NodError> {
    // A forced id that names nothing declared is a typo, not a no-op.
    for forced in &options.force {
        if !desired.iter().any(|want| &want.id == forced) {
            return Err(NodError::config(format!(
                "--force {forced}: not a declared resource"
            )));
        }
    }

    let mut provider = factory.open(command, timeout, env, env_files).await?;
    let handshake = provider.handshake().clone();
    validate_settings(&handshake.settings_schema, settings)?;
    validate_desired(
        &handshake,
        &Desired {
            resources: desired.to_vec(),
            absent: Vec::new(),
            derive: Vec::new(),
        },
    )?;

    if handshake.ownership != OwnershipMode::Marker {
        return Err(NodError::config(format!(
            "provider {} uses ownership `{}`; adoption applies only to `marker`",
            handshake.provider,
            ownership_label(handshake.ownership)
        )));
    }
    if !handshake
        .operations
        .iter()
        .any(|operation| operation == "adopt")
    {
        return Err(NodError::config(format!(
            "provider {} does not declare the `adopt` operation",
            handshake.provider
        )));
    }

    let observed = provider.observe(settings).await?;
    check_kinds(&handshake, &observed.resources, &[])?;
    // The provider's plan is the authority on whether a declaration is already
    // satisfied; attribute equality is not, because a seed's profile is history.
    let plan = provider
        .plan(settings, desired, &observed.resources)
        .await?;
    let changed: Vec<(String, String)> = plan
        .changes
        .iter()
        .map(|change| (change.resource.kind.clone(), change.resource.id.clone()))
        .collect();
    let candidates = decide(&observed.resources, desired, &changed);

    let mut eligible = Vec::new();
    let mut conflicts = Vec::new();
    let mut skipped = 0;
    for candidate in &candidates {
        match &candidate.decision {
            Decision::Eligible => eligible.push(candidate.resource.clone()),
            Decision::Conflict { differences } => {
                if options.force.iter().any(|id| id == &candidate.resource.id) {
                    eligible.push(candidate.resource.clone());
                } else {
                    conflicts.push((candidate.resource.id.clone(), differences.clone()));
                }
            }
            Decision::AlreadyOwned | Decision::Undeclared => skipped += 1,
        }
    }

    let mut adopted = 0;
    let mut adopted_resources = Vec::new();
    let mut failed = Vec::new();
    if options.apply && !eligible.is_empty() {
        let raw = provider
            .invoke_operation(
                "adopt",
                settings,
                serde_json::json!({ "resources": eligible }),
            )
            .await?;
        let result: AdoptResponse = serde_json::from_value(raw).map_err(|error| {
            NodError::provider(format!("provider sent an invalid adopt response: {error}"))
        })?;
        for resource in &eligible {
            match result
                .adopted
                .iter()
                .find(|entry| entry.kind == resource.kind && entry.id == resource.id)
            {
                Some(entry) if entry.ok => {
                    adopted += 1;
                    adopted_resources.push((resource.kind.clone(), resource.id.clone()));
                }
                Some(entry) => failed.push(format!("{}: {}", resource.id, describe_failure(entry))),
                None => failed.push(format!("{}: the provider reported no result", resource.id)),
            }
        }
    }

    Ok(AdoptReport {
        integration: handshake.provider.clone(),
        version: handshake.version.clone(),
        observed: observed.resources.len(),
        unowned: nod_domain::adoption::unowned(&observed.resources, desired, &changed),
        eligible: eligible.len(),
        conflicts,
        skipped,
        adopted,
        adopted_resources,
        failed,
    })
}

/// Human label for an ownership mode, for the error that explains why
/// adoption does not apply.
fn ownership_label(mode: OwnershipMode) -> &'static str {
    match mode {
        OwnershipMode::Marker => "marker",
        OwnershipMode::Namespace => "namespace",
        OwnershipMode::None => "none",
    }
}
