//! Startup self-check for the host the daemon runs on (ADR-029).
//!
//! A host cannot verify the activation that stops the process performing it:
//! the deployer dies with the switch, and the old `unverified` entry would stay
//! forever. The daemon is the one process that can observe that host after the
//! restart, so it does exactly that once, before the first cycle.

use std::path::Path;

use crate::application::context::AppContext;
use crate::domain::errors::NodError;
use crate::domain::health::HealthVerdict;
use crate::domain::sync::now_secs;

/// Probes the local host once and records the verdict in the reconciler state.
///
/// Returns `None` when the fleet has no host marked as `is_self`, which is the
/// normal case for a control plane that is not part of the fleet.
pub async fn execute(
    ctx: &AppContext,
    flake_path: &Path,
    gone_after_secs: u64,
) -> Result<Option<HealthVerdict>, NodError> {
    let hosts = ctx
        .evaluator()
        .discover_hosts_degraded(flake_path, false)
        .await?;
    let Some(local) = hosts.iter().find(|host| host.is_self) else {
        return Ok(None);
    };

    // Observation goes through the deployer so it uses the same target-side
    // deployment lock as every other health verification. A probe error or a
    // busy lock is an unverified host, never a healthy one.
    let profile = ctx.resolved_profile(local).await?;
    let verdict = match ctx
        .deployer_for(local)
        .observe_health(local, &profile)
        .await
    {
        Ok(verdict) => verdict,
        Err(error) => HealthVerdict::Unverified {
            reason: error.to_string(),
        },
    };

    let store = ctx.sync_state()?;
    let Some(mut state) = store.load().await? else {
        // The first cycle has not written a state document yet; there is
        // nothing to attach the verdict to, and inventing one would make the
        // daemon's first save a race.
        return Ok(Some(verdict));
    };

    let now = now_secs();
    state.record_health(&local.name, verdict.clone(), now);
    if let Some(applied) = state.last_applied_rev.clone() {
        state.mark_verified_when_all_healthy(&applied, &hosts, now, gone_after_secs);
    }
    store.save(&state).await?;

    Ok(Some(verdict))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::host::HostEntity;
    use crate::domain::sync::SyncState;

    fn host(name: &str, is_self: bool) -> HostEntity {
        HostEntity::new(name, "10.0.0.1", is_self)
    }

    fn state_with(hosts: &[(&str, HealthVerdict)]) -> SyncState {
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        for (name, verdict) in hosts {
            state.observe_reachable(name, 1);
            state.record_health(name, verdict.clone(), 1);
        }
        state
    }

    #[test]
    fn a_reachable_healthy_fleet_marks_the_revision_verified() {
        let hosts = vec![host("a", false), host("b", true)];
        let mut state = state_with(&[("a", HealthVerdict::Healthy), ("b", HealthVerdict::Healthy)]);

        state.mark_verified_when_all_healthy("abc", &hosts, 1, 86_400);
        assert_eq!(state.last_verified_rev.as_deref(), Some("abc"));
        assert_eq!(state.verified_at, Some(1));
    }

    #[test]
    fn a_stale_verdict_does_not_mark_the_revision_verified() {
        let hosts = vec![host("a", false), host("b", true)];
        let mut state = state_with(&[("a", HealthVerdict::Healthy), ("b", HealthVerdict::Healthy)]);

        state.mark_verified_when_all_healthy(
            "abc",
            &hosts,
            1 + crate::domain::sync::HEALTH_FRESHNESS_SECS + 1,
            86_400,
        );
        assert_eq!(state.last_verified_rev, None);
        assert_eq!(state.verified_at, None);
    }

    #[test]
    fn one_unverified_host_keeps_the_marker_behind() {
        let hosts = vec![host("a", false), host("b", true)];
        let mut state = state_with(&[
            ("a", HealthVerdict::Healthy),
            (
                "b",
                HealthVerdict::Unverified {
                    reason: "no probe".to_string(),
                },
            ),
        ]);

        state.mark_verified_when_all_healthy("abc", &hosts, 1, 86_400);
        assert_eq!(state.last_verified_rev, None);
    }

    #[test]
    fn an_offline_host_keeps_the_marker_behind() {
        let hosts = vec![host("a", false), host("b", true)];
        let mut state = state_with(&[("a", HealthVerdict::Healthy), ("b", HealthVerdict::Healthy)]);
        let policy = crate::domain::sync::RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("b", 2, &policy);

        state.mark_verified_when_all_healthy("abc", &hosts, 1, 86_400);
        assert_eq!(state.last_verified_rev, None);
    }

    #[test]
    fn a_host_without_memory_keeps_the_marker_behind() {
        let hosts = vec![host("a", true), host("b", false)];
        let mut state = state_with(&[("a", HealthVerdict::Healthy)]);

        state.mark_verified_when_all_healthy("abc", &hosts, 1, 86_400);
        assert_eq!(state.last_verified_rev, None);
    }

    #[test]
    fn no_applied_revision_means_no_verified_revision() {
        let hosts = vec![host("a", true)];
        let mut state = SyncState::new("repo", "main");
        state.observe_reachable("a", 1);
        state.record_health("a", HealthVerdict::Healthy, 1);

        state.mark_verified_when_all_healthy("abc", &hosts, 1, 86_400);
        assert_eq!(state.last_verified_rev, None);
    }
}
