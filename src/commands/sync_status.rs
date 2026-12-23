//! `nod sync status` command: read-only view of the reconciler (ADR-028).

use std::path::Path;
use std::sync::Arc;

use colored::Colorize;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::sync::{sync_status, SyncStatusInput};
use crate::application::operations::{OperationsContext, TargetScope};
use crate::commands::output::OutputOptions;
use crate::domain::sync::SyncStatus;
use crate::domain::watch::SyncOptions;

/// Executes the status query and renders it.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    options: SyncOptions,
    scope: Option<TargetScope>,
    drift: bool,
    offline: bool,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_verbose(options.verbose)
        .with_sync_defaults(options);
    let status = sync_status(
        &op_ctx,
        SyncStatusInput {
            scope,
            drift,
            offline,
        },
    )
    .await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::SyncStatus.as_str(), &status)?;
        return Ok(());
    }
    render(&status);
    Ok(())
}

/// Renders a duration since `since` in the largest useful unit.
fn age(
    now: crate::domain::time::Timestamp,
    since: Option<crate::domain::time::Timestamp>,
) -> String {
    let Some(since) = since else {
        return "unknown".to_string();
    };
    let secs = now.signed_duration_since(since).num_seconds().max(0) as u64;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn render(status: &SyncStatus) {
    let now = crate::domain::time::now();

    println!("{} checkout {}", "→".cyan(), short(&status.local_revision));
    match &status.remote_revision {
        Some(remote) => println!("  remote    {}", short(remote)),
        None => println!("  remote    {}", "unreadable".yellow()),
    }
    match &status.applied_revision {
        Some(applied) => println!("  deployed  {}", short(applied)),
        None => println!("  deployed  {}", "never".yellow()),
    }
    match &status.verified_revision {
        Some(verified) if Some(verified.as_str()) == status.applied_revision.as_deref() => {
            match status.verified_at {
                Some(at) => println!(
                    "  verified  {} {}",
                    short(verified).green(),
                    format!("({} ago)", age(now, Some(at))).dimmed()
                ),
                None => println!("  verified  {}", short(verified).green()),
            }
        }
        Some(verified) => println!(
            "  verified  {} {}",
            short(verified),
            "(fleet has moved on)".dimmed()
        ),
        None => println!(
            "  verified  {}",
            "no host set has proven healthy yet".yellow()
        ),
    }
    match status.observed_at {
        Some(at) => println!(
            "  observed  {}",
            format!("{} ago", age(now, Some(at))).dimmed()
        ),
        None => println!("  observed  {}", "unknown".dimmed()),
    }
    match status.behind {
        Some(true) => println!("  {}", "fleet is behind the remote revision".yellow()),
        Some(false) => println!("  {}", "fleet is at the remote revision".green()),
        None => println!("  {}", "cannot tell: the remote is unreadable".dimmed()),
    }
    if status.backoff_secs > 0 {
        println!(
            "  {} backing off for {}s",
            "!".yellow(),
            status.backoff_secs
        );
    }
    if let Some(error) = &status.state_error {
        println!("  {} state unreadable: {error}", "!".yellow());
    }

    for entry in status.conditions.iter().filter(|e| e.label != "reachable") {
        let mut line = format!(
            "  {} {} {} for {}",
            "!".yellow(),
            entry.host.bold(),
            entry.label.yellow(),
            age(now, entry.since)
        );
        if let Some(detail) = &entry.detail {
            line.push_str(&format!(", {detail}"));
        }
        if let Some(seconds) = entry.next_probe_in.filter(|seconds| *seconds > 0) {
            line.push_str(&format!(", next probe in {seconds}s"));
        }
        println!("{line}");
    }

    for host in &status.hosts {
        let label = match &host.health {
            Some(crate::domain::health::HealthVerdict::Degraded { problems }) => {
                format!("degraded: {}", problems.join(", "))
                    .yellow()
                    .to_string()
            }
            Some(crate::domain::health::HealthVerdict::DegradedPreExisting { problems }) => {
                format!("degraded before the deploy: {}", problems.join(", "))
                    .dimmed()
                    .to_string()
            }
            Some(crate::domain::health::HealthVerdict::PendingReboot) => {
                "reboot required".yellow().to_string()
            }
            Some(crate::domain::health::HealthVerdict::Unverified { reason }) => {
                format!("unverified: {reason}").yellow().to_string()
            }
            Some(crate::domain::health::HealthVerdict::Healthy) if host.unreachable => {
                "unreachable".yellow().to_string()
            }
            _ if host.unreachable => "unreachable".yellow().to_string(),
            _ if host.error.is_some() => "check-failed".red().to_string(),
            _ if host.drifted => "drifted".yellow().to_string(),
            _ => "current".green().to_string(),
        };
        println!("  {} {}", host.host.bold(), label);
        if let Some(error) = &host.error {
            println!("      {}", error.dimmed());
        }
    }
    if status.hosts.is_empty() {
        println!("  {}", "drift not checked (pass --drift)".dimmed());
    }
}

fn short(revision: &str) -> &str {
    revision.get(..12).unwrap_or(revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::time::from_unix_secs;

    #[test]
    fn age_picks_the_largest_useful_unit() {
        let now = from_unix_secs(1_000);
        assert_eq!(age(now, Some(from_unix_secs(970))), "30s");
        assert_eq!(age(now, Some(from_unix_secs(700))), "5m");
        assert_eq!(
            age(from_unix_secs(100_000), Some(from_unix_secs(92_800))),
            "2h"
        );
        assert_eq!(
            age(from_unix_secs(200_000), Some(from_unix_secs(27_200))),
            "2d"
        );
    }

    #[test]
    fn age_never_underflows_on_a_clock_that_jumped_back() {
        assert_eq!(age(from_unix_secs(100), Some(from_unix_secs(500))), "0s");
    }

    #[test]
    fn a_missing_timestamp_is_reported_as_unknown() {
        assert_eq!(age(from_unix_secs(100), None), "unknown");
    }
}
