//! `nod sync status` command: read-only view of the reconciler (ADR-028).

use std::path::Path;
use std::sync::Arc;

use colored::Colorize;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::sync::{
    pull_status, sync_status, PullStatusInput, SyncStatusInput,
};
use crate::application::operations::{OperationsContext, TargetScope};
use crate::commands::output::OutputOptions;
use crate::domain::permit::PullPermitStatus;
use crate::domain::sync::{SyncHostStatus, SyncStatus};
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

/// Executes the read-only local pull status operation and renders it.
pub async fn execute_pull_status(ctx: AppContext, output: &OutputOptions) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), Path::new("."));
    let status = pull_status(&op_ctx, PullStatusInput {}).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::PullStatus.as_str(), &status)?;
        return Ok(());
    }
    render_pull(&status);
    Ok(())
}

fn render_pull(status: &PullPermitStatus) {
    println!(
        "{} pull executor {}",
        "→".cyan(),
        if status.enabled {
            "enabled".green().to_string()
        } else {
            "disabled".yellow().to_string()
        }
    );
    if let Some(host) = &status.target_host {
        println!("  target    {}", host.bold());
    }
    println!(
        "  authority epoch {} sequence {}",
        status.authority_epoch, status.last_sequence
    );
    if status.pending.is_empty() {
        println!("  pending   {}", "none".dimmed());
    } else {
        println!("  pending:");
        for permit in &status.pending {
            println!(
                "    {} seq={} {} plan={} closure={}",
                permit.permit_id.bold(),
                permit.sequence,
                permit.action.as_str(),
                short(&permit.plan_hash),
                permit.expected_closure
            );
        }
    }
    match &status.latest_result {
        Some(result) => {
            println!(
                "  last      {} seq={} {} stage={} status={:?}",
                result.permit_id.bold(),
                result.sequence,
                result.action.as_str(),
                result.stage,
                result.status
            );
            if let Some(detail) = &result.detail {
                println!("      {}", detail.dimmed());
            }
            for finding in &result.findings {
                println!("      finding   {}", finding.summary);
            }
            if let Some(rollback) = &result.local_rollback {
                println!(
                    "      rollback  {} previous={}",
                    rollback.status.as_str(),
                    rollback.previous_closure.as_deref().unwrap_or("none")
                );
                if let Some(reason) = &rollback.reason_code {
                    println!("      reason    {reason}");
                }
            }
        }
        None => println!("  last      {}", "none".dimmed()),
    }
    println!("  executed  {}", status.executed_count);
    println!(
        "  local rollback {}",
        if status.local_rollback.enabled {
            "enabled".green().to_string()
        } else {
            "disabled".yellow().to_string()
        }
    );
    if let Some(in_flight) = &status.local_rollback.in_flight {
        println!(
            "    in-flight permit={} stage={} target={}",
            in_flight.permit_id,
            in_flight.stage.as_str(),
            in_flight.target_closure
        );
    }
    if let Some(outcome) = status.local_rollback.outcomes.last() {
        println!(
            "    last      {} previous={} reason={}",
            outcome.status.as_str(),
            outcome.previous_closure.as_deref().unwrap_or("none"),
            outcome.reason_code.as_deref().unwrap_or("none")
        );
    }
    if !status.local_rollback.quarantine.is_empty() {
        println!(
            "    quarantined {} closure(s)",
            status.local_rollback.quarantine.len()
        );
    }
    println!("  boot assessment {}", status.boot_assessment.state);
    if status.boot_assessment.boot_change_pending {
        println!("    boot change pending (kernel/initrd/params change takes effect on reboot)");
    }
    if let Some(outcome) = &status.boot_assessment.last_outcome {
        println!(
            "    last      {} target={} booted={}",
            outcome.outcome.as_str(),
            outcome.target_closure.as_deref().unwrap_or("none"),
            outcome.booted_closure.as_deref().unwrap_or("none")
        );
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
    if !status.verified_history.is_empty() {
        let history = status
            .verified_history
            .iter()
            .map(|revision| short(revision))
            .collect::<Vec<_>>()
            .join(" -> ");
        println!("  history   {history}");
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
    if let Some(error) = &status.rollout_error {
        println!("  {} rollout state unreadable: {error}", "!".yellow());
    }
    if let Some(rollout) = &status.rollout {
        println!(
            "  rollout   revision {} phase {} wave {} epoch {} plan {}",
            short(&rollout.revision),
            rollout.phase.as_str(),
            rollout.wave_index,
            rollout.authority_epoch,
            short(&rollout.plan_hash)
        );
        if !rollout.pending_permits.is_empty() {
            println!(
                "  pending permits: {}",
                rollout
                    .pending_permits
                    .values()
                    .map(|pending| format!(
                        "{}:{}@{}",
                        pending.host,
                        pending.permit.action.as_str(),
                        pending.permit.sequence
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for host in rollout.hosts.values() {
            println!(
                "    {} {:?}{}",
                host.host.bold(),
                host.state,
                host.detail
                    .as_ref()
                    .map(|detail| format!(" — {detail}"))
                    .unwrap_or_default()
                    .dimmed()
            );
        }
        for node in rollout.integrations.values() {
            println!(
                "    integration {} {:?} {:?} rev {} plan {}{}",
                node.name.bold(),
                node.phase,
                node.state,
                short(&node.revision),
                node.plan_hash.as_deref().map(short).unwrap_or("-"),
                node.detail
                    .as_ref()
                    .map(|detail| format!(" — {detail}"))
                    .unwrap_or_default()
                    .dimmed()
            );
        }
    }
    if let Some(pull) = &status.pull {
        println!(
            "  pull      {} pending {} epoch {} seq {}",
            if pull.enabled { "enabled" } else { "disabled" },
            pull.pending.len(),
            pull.authority_epoch,
            pull.last_sequence
        );
        if let Some(result) = &pull.latest_result {
            println!(
                "    last    {} {:?} stage={}",
                result.permit_id.bold(),
                result.status,
                result.stage
            );
        }
    }

    for entry in status.conditions.iter().filter(|e| e.label != "reachable") {
        let disposition = if entry.pending {
            "pending (intermittent absence excused)".to_string()
        } else if entry.label == "misconfigured" {
            "blocking (observed defect)".to_string()
        } else if entry.availability == Some(crate::domain::config::HostAvailability::AlwaysOn) {
            "blocking (always-on)".to_string()
        } else if entry.availability.is_some() {
            "blocking".to_string()
        } else {
            "availability not inspected (pass --drift)".to_string()
        };
        let mut line = format!(
            "  {} {} {} for {} [{}]",
            "!".yellow(),
            entry.host.bold(),
            entry.label.yellow(),
            age(now, entry.since),
            disposition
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
        for line in render_host(host) {
            println!("{line}");
        }
    }
    if status.hosts.is_empty() {
        println!("  {}", "drift not checked (pass --drift)".dimmed());
    }
}

fn render_host(host: &SyncHostStatus) -> Vec<String> {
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
    let disposition = if host.pending {
        format!(" {}", "pending/absent".yellow())
    } else if host.unreachable {
        format!(" {}", "blocking".red())
    } else {
        String::new()
    };
    let mut lines = vec![format!(
        "  {} [{}]{} {label}",
        host.host.bold(),
        host.availability.as_str().dimmed(),
        disposition
    )];
    if let Some(error) = &host.error {
        lines.push(format!("      {}", error.dimmed()));
    }
    if let Some(detail) = &host.detail {
        lines.push(format!("      {}", detail.dimmed()));
    }
    if host.pending {
        lines.push(format!(
            "      {}",
            "intermittent host is absent; verification excuses the absence (ADR-090)".dimmed()
        ));
    } else if host.unreachable {
        lines.push(format!(
            "      {}",
            "unreachable host blocks verification (ADR-090)".dimmed()
        ));
    }
    lines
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

    fn host_with_detail(unreachable: bool, detail: Option<&str>) -> SyncHostStatus {
        SyncHostStatus {
            host: "atlas".into(),
            availability: crate::domain::config::HostAvailability::AlwaysOn,
            pending: false,
            drifted: false,
            unreachable,
            current: None,
            target: None,
            error: None,
            detail: detail.map(str::to_string),
            health: None,
            health_at: None,
        }
    }

    #[test]
    fn reachability_detail_is_rendered_under_the_host_status() {
        for detail in [
            "transport error: peer did not answer",
            "Permission denied (publickey)",
            "deferred: offline retry not due",
        ] {
            let lines = render_host(&host_with_detail(true, Some(detail)));
            assert!(
                lines.iter().any(|line| line.contains(detail)),
                "missing detail `{detail}` in {lines:?}"
            );
        }
        let lines = render_host(&host_with_detail(false, None));
        assert_eq!(lines.len(), 1, "got: {lines:?}");
    }
}
