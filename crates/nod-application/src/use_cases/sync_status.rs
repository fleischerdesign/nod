//! Read-only view of the reconciler (ADR-028).
//!
//! The command answers three questions without touching the fleet: where is the
//! checkout, where is the branch, and what did the last cycle record. Drift is
//! opt-in because it evaluates every selected host's declared closure; it does
//! not build, so the cheap view stays cheap and a status query cannot change
//! the store.

use std::path::Path;
use std::sync::Arc;

use crate::context::AppContext;
use crate::use_cases::sync_inspect::{inspect_hosts, Reachability};
use nod_domain::config::HostAvailability;
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::sync::{
    now_secs, HostCondition, HostStateEntry, ProbePolicy, RetryPolicy, SyncHostStatus, SyncState,
    SyncStatus,
};
use nod_domain::time::{from_unix_secs, from_unix_secs_opt};
use nod_domain::watch::SyncOptions;

/// Operator-facing detail for a host that did not answer or was not inspected.
fn reachability_detail(reachability: &Reachability) -> Option<String> {
    match reachability {
        Reachability::Reachable => None,
        Reachability::Unreachable { detail } => detail.clone(),
        Reachability::Misconfigured { detail } => Some(detail.clone()),
        Reachability::Deferred { reason } => Some(format!("deferred: {reason}")),
    }
}

/// Builds a [`SyncStatus`] snapshot.
pub struct SyncStatusUseCase {
    ctx: Arc<AppContext>,
}

impl SyncStatusUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    /// Reports revisions and stored state; inspects hosts when `hosts` is given.
    pub async fn execute(
        &self,
        flake_path: &Path,
        options: &SyncOptions,
        hosts: Option<Vec<HostEntity>>,
    ) -> Result<SyncStatus, NodError> {
        self.execute_with(flake_path, options, hosts, false).await
    }

    /// Like [`Self::execute`], optionally skipping the remote-head check.
    ///
    /// When `offline` is true, `remote_revision` and `behind` are `None`:
    /// no network call is attempted and the answer says it could not compare.
    pub async fn execute_with(
        &self,
        flake_path: &Path,
        options: &SyncOptions,
        hosts: Option<Vec<HostEntity>>,
        offline: bool,
    ) -> Result<SyncStatus, NodError> {
        let git = self.ctx.git_port()?;
        let state_store = self.ctx.sync_state()?;
        let fresh = || {
            SyncState::new(
                format!("{}/{}", options.remote, options.branch),
                options.branch.clone(),
            )
        };
        // An unreadable state is reported, not fatal: the revisions are still
        // useful, and a status command that dies on a file mode helps nobody.
        let (mut state, state_error) = match state_store.load().await {
            Ok(Some(state)) => (state, None),
            Ok(None) => (fresh(), None),
            Err(error) => (fresh(), Some(error.to_string())),
        };
        state.normalize_verified_history();

        let local_revision = git.local_head(flake_path).await?;
        let remote_revision = if offline {
            None
        } else {
            git.remote_head(flake_path, &options.remote, &options.branch)
                .await
                .ok()
        };

        // `None` means "cannot be answered", not "in sync": an unreachable
        // remote and a stale checkout are different states and stay distinct.
        let behind = match (&remote_revision, &state.last_applied_rev) {
            (Some(remote), Some(applied)) => Some(remote != applied),
            (Some(_), None) => Some(true),
            (None, _) => None,
        };

        let host_availability: std::collections::BTreeMap<String, HostAvailability> = hosts
            .as_ref()
            .map(|hosts| {
                hosts
                    .iter()
                    .map(|host| (host.name.clone(), host.availability()))
                    .collect()
            })
            .unwrap_or_default();
        let mut host_statuses = Vec::new();
        if let Some(hosts) = hosts {
            let inspections = inspect_hosts(
                &self.ctx,
                flake_path,
                hosts,
                options.concurrency,
                options.verbose,
                // A status query was asked to observe: it must not inherit the
                // daemon's retry memory and report a host it did not probe.
                &ProbePolicy::probe_all(),
            )
            .await?;
            host_statuses = inspections
                .into_iter()
                .map(|inspection| {
                    let name = inspection.host.name.clone();
                    let availability = inspection.host.availability();
                    let pending = availability == HostAvailability::Intermittent
                        && matches!(
                            inspection.reachability,
                            Reachability::Unreachable { .. } | Reachability::Deferred { .. }
                        );
                    let drifted = inspection.drifted();
                    let unreachable = inspection.is_unreachable();
                    let current = inspection.current.map(|path| path.display().to_string());
                    let target = inspection
                        .declared
                        .closure()
                        .map(|closure| closure.out_path.display().to_string());
                    let error = inspection.declared.failure().map(|error| error.to_string());
                    let detail = reachability_detail(&inspection.reachability);
                    let memory = state.hosts.get(&name);
                    let health = memory.and_then(|memory| memory.health.clone());
                    let health_at = from_unix_secs_opt(memory.and_then(|memory| memory.health_at));
                    SyncHostStatus {
                        host: name,
                        availability,
                        pending,
                        drifted,
                        unreachable,
                        current,
                        target,
                        error,
                        detail,
                        health,
                        health_at,
                    }
                })
                .collect();
        }

        let (rollout, rollout_error) = match self.ctx.gitops_rollout() {
            Some(store) => match store.load().await {
                Ok(rollout) => (rollout, None),
                Err(error) => (None, Some(error.to_string())),
            },
            None => (None, None),
        };
        let pull_enabled = self
            .ctx
            .node_config()
            .and_then(|config| config.gitops.as_ref())
            .is_some_and(|gitops| gitops.pull.enabled);
        let mut pull = match self.ctx.pull_permit_state() {
            Some(store) if pull_enabled => match store.load().await {
                Ok(Some(state)) => Some(state.status(pull_enabled)),
                Ok(None) => Some(nod_domain::permit::PullPermitStatus {
                    enabled: pull_enabled,
                    target_host: Some(self.ctx.system().hostname()).filter(|host| !host.is_empty()),
                    ..Default::default()
                }),
                Err(error) => {
                    tracing::warn!(%error, "cannot read pull permit state for status");
                    Some(nod_domain::permit::PullPermitStatus {
                        enabled: pull_enabled,
                        target_host: Some(self.ctx.system().hostname())
                            .filter(|host| !host.is_empty()),
                        ..Default::default()
                    })
                }
            },
            _ => None,
        };
        if let Some(status) = pull.as_mut() {
            status.boot_assessment =
                crate::use_cases::boot_assessment::current_boot_assessment_status(&self.ctx)
                    .await
                    .unwrap_or_default();
        }
        let backoff_secs = state.backoff_remaining(now_secs());
        let policy = RetryPolicy::from_options(options);
        let conditions = state
            .hosts
            .iter()
            .map(|(host, memory)| {
                let availability = host_availability.get(host).copied();
                let pending = availability == Some(HostAvailability::Intermittent)
                    && matches!(memory.condition, HostCondition::Offline { .. });
                HostStateEntry {
                    host: host.clone(),
                    availability,
                    pending,
                    label: if memory.condition.is_gone(now_secs(), policy.gone_after_secs) {
                        "gone".to_string()
                    } else {
                        memory.condition.label().to_string()
                    },
                    since: memory.condition.since().map(from_unix_secs),
                    next_probe_in: match memory.condition {
                        HostCondition::Offline { next_probe_at, .. } => {
                            Some(next_probe_at.saturating_sub(now_secs()))
                        }
                        _ => None,
                    },
                    detail: match &memory.condition {
                        HostCondition::Misconfigured { detail, .. } => Some(detail.clone()),
                        HostCondition::Offline { attempts, .. } => Some(match attempts {
                            1 => "1 failed probe".to_string(),
                            failed => format!("{failed} failed probes"),
                        }),
                        HostCondition::Reachable => None,
                    },
                }
            })
            .collect();

        Ok(SyncStatus {
            local_revision,
            remote_revision,
            applied_revision: state.last_applied_rev,
            verified_revision: state.last_verified_rev,
            verified_at: from_unix_secs_opt(state.verified_at),
            verified_history: state.verified_history,
            behind,
            backoff_secs,
            observed_at: from_unix_secs_opt(state.saved_at),
            conditions,
            hosts: host_statuses,
            state_error,
            rollout,
            rollout_error,
            pull,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reachability_detail_surfaces_unreachable_misconfigured_and_deferred_causes() {
        assert_eq!(reachability_detail(&Reachability::Reachable), None);
        assert_eq!(
            reachability_detail(&Reachability::Unreachable { detail: None }),
            None
        );
        assert_eq!(
            reachability_detail(&Reachability::Unreachable {
                detail: Some("transport error: connect refused".into()),
            }),
            Some("transport error: connect refused".into())
        );
        assert_eq!(
            reachability_detail(&Reachability::Misconfigured {
                detail: "Permission denied (publickey)".into(),
            }),
            Some("Permission denied (publickey)".into())
        );
        assert_eq!(
            reachability_detail(&Reachability::Deferred {
                reason: "offline retry not due".into(),
            }),
            Some("deferred: offline retry not due".into())
        );
    }
}
