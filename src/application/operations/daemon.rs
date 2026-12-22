//! Daemon control operations backed by [`DaemonControlPort`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::application::contract::ApiError;
use crate::application::operations::{discover_hosts, local_hostname, OperationsContext};
use crate::domain::control::{
    DaemonEndpointStatus, DaemonErrorBody, DaemonStatusResult, DaemonTarget, EventSubscription,
    ResolvedDaemonTarget, RuntimeMetrics, RuntimeSnapshot, ScopeSummary, TriggerOutcome,
    DEFAULT_DAEMON_SOCKET,
};
use crate::domain::daemon_ownership::{
    declared_conflicts, scopes_overlap, DeclaredDaemon, OwnershipConflict,
};
use crate::domain::event::{EventCursor, EventsPage};
use crate::domain::governance::PolicyHost;
use crate::domain::time::now;

/// Input for `daemon_fleet_status` (empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonFleetStatusInput {}

/// Output for `daemon_fleet_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonFleetStatusOutput {
    /// Per-host endpoint results.
    pub daemons: Vec<DaemonEndpointStatus>,
    /// Overlap or configuration warnings.
    pub warnings: Vec<String>,
}

/// Input for `daemon_ownership` (empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonOwnershipInput {}

/// One declared daemon in the fleet ownership report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeclaredDaemonInfo {
    /// Host name in the fleet inventory.
    pub host: String,
    /// Whether the host declares its daemon enabled.
    pub enable: bool,
    /// Socket the declared daemon binds.
    pub socket: String,
    /// Declared ownership scope.
    pub scope: ScopeSummary,
    /// Whether this declaration is the local machine.
    #[serde(default)]
    pub is_self: bool,
}

/// Output for `daemon_ownership`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonOwnershipOutput {
    /// Every declared daemon endpoint in deterministic host order.
    pub daemons: Vec<DeclaredDaemonInfo>,
    /// Conservative overlap conflicts among enabled declarations.
    pub conflicts: Vec<OwnershipConflict>,
}

/// Output for `daemon_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatusOutput {
    /// Current runtime snapshot.
    pub snapshot: RuntimeSnapshot,
}

/// Output for `daemon_metrics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonMetricsOutput {
    /// Runtime counters from the daemon snapshot.
    pub metrics: RuntimeMetrics,
}

/// Input for `daemon_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonEventsInput {
    /// Which daemon instance to query (defaults to the local socket).
    #[serde(default)]
    pub target: DaemonTarget,
    /// Return records after this cursor (mutually exclusive with `tail`).
    #[serde(default)]
    pub after: Option<EventCursor>,
    /// Return the last N records (mutually exclusive with `after`).
    #[serde(default)]
    pub tail: Option<u32>,
    /// Maximum records to return (default 100, max 1000).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Output for `daemon_trigger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonTriggerOutput {
    /// Whether a sweep started or was queued.
    pub outcome: TriggerOutcome,
}

/// Output for `daemon_pause`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonPauseOutput {
    /// Always `true`.
    #[schemars(extend("const" = true))]
    pub paused: bool,
}

/// Output for `daemon_resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonResumeOutput {
    /// Always `false`.
    #[schemars(extend("const" = false))]
    pub paused: bool,
}

/// Output for `daemon_reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonReloadOutput {
    /// Number of providers loaded.
    pub providers: u32,
}

/// Output for `daemon_drain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonDrainOutput {
    /// Always `true`.
    #[schemars(extend("const" = true))]
    pub draining: bool,
}

/// Resolves a public daemon target to a local socket or an SSH transport.
///
/// An explicit target socket always wins. Otherwise a remote host uses the
/// `daemon.socket` from its inventory `nod_config`, and the local default
/// socket is used when no inventory entry was resolved.
pub(crate) async fn resolve_daemon_target(
    ctx: &OperationsContext,
    target: &DaemonTarget,
) -> Result<ResolvedDaemonTarget, ApiError> {
    let explicit_socket = target.socket.clone();
    let default_socket = || {
        explicit_socket
            .clone()
            .unwrap_or_else(|| DEFAULT_DAEMON_SOCKET.to_string())
    };
    if target.is_local() {
        return Ok(ResolvedDaemonTarget::Local {
            socket: default_socket(),
        });
    }
    let requested = target.host.as_deref().unwrap_or("local");
    let app = ctx.app()?;
    let hosts = discover_hosts(ctx).await?;
    let Some(host) = hosts.into_iter().find(|host| host.name == requested) else {
        if requested == local_hostname() {
            return Ok(ResolvedDaemonTarget::Local {
                socket: default_socket(),
            });
        }
        return Err(ApiError::scope_unknown_host(format!(
            "no host matched target '{requested}'"
        )));
    };
    let socket = explicit_socket.unwrap_or_else(|| host.nod_config.daemon.socket.clone());
    if host.is_self || host.name == local_hostname() {
        return Ok(ResolvedDaemonTarget::Local { socket });
    }
    let profile = app.resolved_profile(&host).await?;
    let destination = if host.target_host.is_empty() {
        host.name
    } else {
        host.target_host
    };
    Ok(ResolvedDaemonTarget::Ssh {
        host: destination,
        profile,
        socket,
    })
}

fn target_policy_host(target: &ResolvedDaemonTarget) -> PolicyHost {
    let name = match target {
        ResolvedDaemonTarget::Local { .. } => local_hostname(),
        ResolvedDaemonTarget::Ssh { host, .. } => host.clone(),
    };
    PolicyHost {
        name,
        tags: Vec::new(),
        role: String::new(),
    }
}

/// Reads a daemon's runtime snapshot.
pub async fn daemon_status(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonStatusOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_status", &[target_policy_host(&target)], now())?;
    let snapshot = ctx.daemon()?.status(&target).await?;
    Ok(DaemonStatusOutput { snapshot })
}

/// Reads a daemon's runtime metrics.
pub async fn daemon_metrics(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonMetricsOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_metrics", &[target_policy_host(&target)], now())?;
    let snapshot = ctx.daemon()?.status(&target).await?;
    Ok(DaemonMetricsOutput {
        metrics: snapshot.metrics,
    })
}

/// Queries every discovered host's daemon concurrently.
pub async fn daemon_fleet_status(
    ctx: &OperationsContext,
    _input: DaemonFleetStatusInput,
) -> Result<DaemonFleetStatusOutput, ApiError> {
    let port = ctx.daemon()?;
    let app = ctx.app()?;
    let hosts = discover_hosts(ctx).await?;
    let hostname = local_hostname();
    let daemon_hosts: Vec<PolicyHost> = hosts
        .iter()
        .filter(|host| host.nod_config.daemon.enable)
        .map(PolicyHost::from_host)
        .collect();
    ctx.authorize("daemon_fleet_status", &daemon_hosts, now())?;

    let mut tasks = JoinSet::new();
    for host in hosts {
        if !host.nod_config.daemon.enable {
            continue;
        }
        let port = port.clone();
        let app = app.clone();
        let hostname = hostname.clone();
        tasks.spawn(async move {
            let host_name = host.name.clone();
            let socket = host.nod_config.daemon.socket.clone();
            let resolved = if host.is_self || host.name == hostname {
                Ok(ResolvedDaemonTarget::Local {
                    socket: socket.clone(),
                })
            } else {
                app.resolved_profile(&host).await.map(|profile| {
                    let destination = if host.target_host.is_empty() {
                        host.name
                    } else {
                        host.target_host
                    };
                    ResolvedDaemonTarget::Ssh {
                        host: destination,
                        profile,
                        socket: socket.clone(),
                    }
                })
            };
            match resolved {
                Ok(target) => {
                    let socket = target.socket().to_string();
                    let result = match port.status(&target).await {
                        Ok(snapshot) => DaemonStatusResult::ok(snapshot),
                        Err(error) => {
                            let api: ApiError = error.into();
                            DaemonStatusResult::err(daemon_error_body(api))
                        }
                    };
                    DaemonEndpointStatus {
                        host: host_name,
                        socket,
                        result,
                    }
                }
                Err(error) => {
                    let api: ApiError = error.into();
                    DaemonEndpointStatus {
                        host: host_name,
                        socket,
                        result: DaemonStatusResult::err(daemon_error_body(api)),
                    }
                }
            }
        });
    }

    let mut daemons = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let endpoint = joined.map_err(|error| {
            ApiError::from(crate::domain::errors::NodError::internal(format!(
                "daemon status task failed: {error}"
            )))
        })?;
        daemons.push(endpoint);
    }
    daemons.sort_by(|left, right| {
        left.host
            .cmp(&right.host)
            .then_with(|| left.socket.cmp(&right.socket))
    });

    let mut warnings = Vec::new();
    let snapshots: Vec<(&str, &RuntimeSnapshot)> = daemons
        .iter()
        .filter_map(|endpoint| {
            endpoint
                .result
                .snapshot
                .as_ref()
                .map(|snapshot| (endpoint.host.as_str(), snapshot))
        })
        .collect();
    for (index, (left_host, left)) in snapshots.iter().enumerate() {
        for (right_host, right) in snapshots.iter().skip(index + 1) {
            if left.repo == right.repo
                && left.branch == right.branch
                && scopes_overlap(&left.scope, &right.scope)
            {
                warnings.push(format!(
                    "daemons on {left_host} and {right_host} reconcile the same repo/branch with overlapping scopes"
                ));
            }
        }
    }

    Ok(DaemonFleetStatusOutput { daemons, warnings })
}

/// Reports declared daemon ownership scopes and conservative conflicts.
pub async fn daemon_ownership(
    ctx: &OperationsContext,
    _input: DaemonOwnershipInput,
) -> Result<DaemonOwnershipOutput, ApiError> {
    let hosts = discover_hosts(ctx).await?;
    let policy_hosts: Vec<PolicyHost> = hosts.iter().map(PolicyHost::from_host).collect();
    ctx.authorize("daemon_ownership", &policy_hosts, now())?;

    let local = local_hostname();
    let mut entries: Vec<(DeclaredDaemon, bool)> = hosts
        .iter()
        .map(|host| {
            let is_self = host.is_self || host.name == local;
            (DeclaredDaemon::from_host(host), is_self)
        })
        .collect();
    entries.sort_by(|left, right| left.0.host.cmp(&right.0.host));

    let declared: Vec<DeclaredDaemon> = entries.iter().map(|(daemon, _)| daemon.clone()).collect();
    let daemons = entries
        .into_iter()
        .map(|(daemon, is_self)| DeclaredDaemonInfo {
            host: daemon.host,
            enable: daemon.enable,
            socket: daemon.socket,
            scope: daemon.scope,
            is_self,
        })
        .collect();
    let conflicts = declared_conflicts(&declared);
    Ok(DaemonOwnershipOutput { daemons, conflicts })
}

fn daemon_error_body(api: ApiError) -> DaemonErrorBody {
    DaemonErrorBody {
        kind: api.body.kind.as_str().to_string(),
        code: api.body.code,
        message: api.body.message,
        retryable: api.body.retryable,
        hint: api.body.hint,
        details: api.body.details,
    }
}

/// Reads a page of event records from a daemon.
pub async fn daemon_events(
    ctx: &OperationsContext,
    input: DaemonEventsInput,
) -> Result<EventsPage, ApiError> {
    if input.after.is_some() && input.tail.is_some() {
        return Err(ApiError::invalid_input(
            "after and tail are mutually exclusive",
        ));
    }
    let limit = input.limit.unwrap_or(100);
    if limit == 0 || limit > 1000 {
        return Err(ApiError::invalid_input("limit must be between 1 and 1000"));
    }
    let tail = if input.after.is_none() {
        Some(input.tail.unwrap_or(100))
    } else {
        None
    };
    let target = resolve_daemon_target(ctx, &input.target).await?;
    ctx.authorize("daemon_events", &[target_policy_host(&target)], now())?;
    let page = ctx
        .daemon()?
        .events_read(&target, input.after.as_ref(), tail, Some(limit))
        .await?;
    Ok(page)
}

/// Subscribes to the event stream of a daemon (CLI-only follow mode).
pub async fn daemon_events_follow(
    ctx: &OperationsContext,
    input: DaemonEventsInput,
) -> Result<EventSubscription, ApiError> {
    let target = resolve_daemon_target(ctx, &input.target).await?;
    ctx.authorize("daemon_events", &[target_policy_host(&target)], now())?;
    let subscription = ctx.daemon()?.events_follow(&target, input.after).await?;
    Ok(subscription)
}

/// Triggers a sweep now or queues it behind the active activity.
pub async fn daemon_trigger(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonTriggerOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_trigger", &[target_policy_host(&target)], now())?;
    let outcome = ctx.daemon()?.trigger(&target).await?;
    Ok(DaemonTriggerOutput { outcome })
}

/// Pauses daemon sweeps and provider runs.
pub async fn daemon_pause(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonPauseOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_pause", &[target_policy_host(&target)], now())?;
    ctx.daemon()?.pause(&target).await?;
    Ok(DaemonPauseOutput { paused: true })
}

/// Resumes daemon scheduling.
pub async fn daemon_resume(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonResumeOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_resume", &[target_policy_host(&target)], now())?;
    ctx.daemon()?.resume(&target).await?;
    Ok(DaemonResumeOutput { paused: false })
}

/// Reloads daemon providers and declaration.
pub async fn daemon_reload(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonReloadOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_reload", &[target_policy_host(&target)], now())?;
    let providers = ctx.daemon()?.reload(&target).await?;
    Ok(DaemonReloadOutput { providers })
}

/// Drains and stops the daemon.
pub async fn daemon_drain(
    ctx: &OperationsContext,
    input: DaemonTarget,
) -> Result<DaemonDrainOutput, ApiError> {
    let target = resolve_daemon_target(ctx, &input).await?;
    ctx.authorize("daemon_drain", &[target_policy_host(&target)], now())?;
    ctx.daemon()?.drain(&target).await?;
    Ok(DaemonDrainOutput { draining: true })
}

#[cfg(test)]
mod operation_tests {
    use super::*;
    use crate::application::context::AppContext;
    use crate::domain::control::{
        Activity, DaemonTarget, EventSubscription, FollowCloseReason, FollowItem, Lifecycle,
        ResolvedDaemonTarget, RuntimeSnapshot, ScheduleSnapshot, ScopeSummary, TriggerOutcome,
    };
    use crate::domain::errors::NodError;
    use crate::domain::host::{BuilderHost, HostEntity};
    use crate::domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use crate::domain::time::from_unix_secs;
    use async_trait::async_trait;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// State of a past events.read call.
    type EventsArgs = (Option<EventCursor>, Option<u32>, Option<u32>);

    struct FakeDaemon {
        snapshot: RuntimeSnapshot,
        trigger_outcome: TriggerOutcome,
        trigger_error: Option<DaemonControlError>,
        fail_host: Option<String>,
        status_calls: Mutex<usize>,
        events_args: Mutex<Option<EventsArgs>>,
        controls: Mutex<Vec<String>>,
        last_target: Mutex<Option<ResolvedDaemonTarget>>,
    }

    impl FakeDaemon {
        fn new(snapshot: RuntimeSnapshot) -> Self {
            Self {
                snapshot,
                trigger_outcome: TriggerOutcome::Started,
                trigger_error: None,
                fail_host: None,
                status_calls: Mutex::new(0),
                events_args: Mutex::new(None),
                controls: Mutex::new(Vec::new()),
                last_target: Mutex::new(None),
            }
        }
    }

    fn target_host_name(target: &ResolvedDaemonTarget) -> Option<&str> {
        match target {
            ResolvedDaemonTarget::Local { .. } => None,
            ResolvedDaemonTarget::Ssh { host, .. } => Some(host.as_str()),
        }
    }

    #[async_trait]
    impl DaemonControlPort for FakeDaemon {
        async fn auth_resolve(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<crate::domain::actor::Actor, DaemonControlError> {
            Ok(crate::domain::actor::Actor::default())
        }

        async fn status(
            &self,
            target: &ResolvedDaemonTarget,
        ) -> Result<RuntimeSnapshot, DaemonControlError> {
            *self.status_calls.lock().unwrap() += 1;
            *self.last_target.lock().unwrap() = Some(target.clone());
            if self
                .fail_host
                .as_deref()
                .is_some_and(|host| Some(host) == target_host_name(target))
            {
                return Err(DaemonControlError::Unavailable("connection refused".into()));
            }
            Ok(self.snapshot.clone())
        }

        async fn events_read(
            &self,
            _target: &ResolvedDaemonTarget,
            after: Option<&EventCursor>,
            tail: Option<u32>,
            limit: Option<u32>,
        ) -> Result<EventsPage, DaemonControlError> {
            *self.events_args.lock().unwrap() = Some((after.cloned(), tail, limit));
            Ok(EventsPage {
                records: Vec::new(),
                next_cursor: None,
                latest_cursor: None,
                truncated: false,
            })
        }

        async fn events_follow(
            &self,
            _target: &ResolvedDaemonTarget,
            _after: Option<EventCursor>,
        ) -> Result<EventSubscription, DaemonControlError> {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let _ = tx
                .send(FollowItem::Closed(FollowCloseReason::Shutdown))
                .await;
            Ok(EventSubscription {
                subscription_id: "sub-1".to_string(),
                receiver: rx,
            })
        }

        async fn trigger(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<TriggerOutcome, DaemonControlError> {
            self.controls.lock().unwrap().push("trigger".into());
            if let Some(error) = &self.trigger_error {
                return Err(error.clone());
            }
            Ok(self.trigger_outcome)
        }

        async fn pause(&self, _target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            self.controls.lock().unwrap().push("pause".into());
            Ok(())
        }

        async fn resume(&self, _target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            self.controls.lock().unwrap().push("resume".into());
            Ok(())
        }

        async fn reload(&self, _target: &ResolvedDaemonTarget) -> Result<u32, DaemonControlError> {
            self.controls.lock().unwrap().push("reload".into());
            Ok(3)
        }

        async fn drain(&self, _target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            self.controls.lock().unwrap().push("drain".into());
            Ok(())
        }

        async fn approval_create(
            &self,
            _target: &ResolvedDaemonTarget,
            _capability: Option<&str>,
            _plan_hash: Option<&str>,
            _ttl_secs: Option<u64>,
            _request_id: Option<uuid::Uuid>,
        ) -> Result<crate::domain::ports::approval_store::Approval, DaemonControlError> {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn approval_request(
            &self,
            _target: &ResolvedDaemonTarget,
            _capability: &str,
            _plan_hash: Option<&str>,
            _reason: &str,
            _ttl_secs: Option<u64>,
        ) -> Result<crate::domain::ports::approval_store::ApprovalRequest, DaemonControlError>
        {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn approval_list(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<crate::domain::ports::approval_store::ApprovalSnapshot, DaemonControlError>
        {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn approval_consume(
            &self,
            _target: &ResolvedDaemonTarget,
            _approval_id: uuid::Uuid,
            _capability: &str,
            _plan_hash: Option<&str>,
        ) -> Result<crate::domain::ports::approval_store::Approval, DaemonControlError> {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn audit_record(
            &self,
            _target: &ResolvedDaemonTarget,
            _entry: &crate::domain::audit::AuditEntry,
        ) -> Result<crate::domain::audit::AuditEntry, DaemonControlError> {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn audit_list(
            &self,
            _target: &ResolvedDaemonTarget,
            _host: Option<&str>,
            _limit: Option<usize>,
        ) -> Result<Vec<crate::domain::audit::AuditEntry>, DaemonControlError> {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn audit_verify(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<crate::domain::ports::audit_store::AuditVerifyResult, DaemonControlError>
        {
            Err(DaemonControlError::Internal("not implemented".into()))
        }

        async fn audit_info(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<crate::domain::ports::audit_store::AuditInfo, DaemonControlError> {
            Err(DaemonControlError::Internal("not implemented".into()))
        }
    }

    fn snapshot() -> RuntimeSnapshot {
        RuntimeSnapshot {
            schema_version: 1,
            instance_id: "11111111-1111-4111-8111-111111111111".to_string(),
            pid: 42,
            version: "3.0.0".to_string(),
            started_at: from_unix_secs(1_700_000_000),
            lifecycle: Lifecycle::Running,
            paused: false,
            activity: Activity::Idle,
            schedule: ScheduleSnapshot {
                next_sweep_at: None,
                next_gate_at: None,
                interval_secs: 60,
                gate_interval_secs: 15,
                backoff_until: None,
                backoff_rev: None,
            },
            providers: Vec::new(),
            last_cycle: None,
            pending_trigger: None,
            last_gate: None,
            metrics: crate::domain::control::RuntimeMetrics::default(),
            scope: ScopeSummary {
                all: true,
                ..Default::default()
            },
            repo: "origin/main".to_string(),
            branch: "main".to_string(),
            flake_path: "/flake".to_string(),
            state_dir: "/var/lib/nod".to_string(),
        }
    }

    struct FakeEvaluator {
        hosts: Vec<HostEntity>,
    }

    #[async_trait]
    impl EvaluatorPort for FakeEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(self.hosts.clone())
        }

        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }
    }

    struct NoDeployer;

    #[async_trait]
    impl DeployerPort for NoDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn current_closure(
            &self,
            _: &HostEntity,
            _: &crate::domain::host::SshProfile,
        ) -> Result<Option<PathBuf>, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &crate::domain::host::SshProfile,
            _: &Path,
            _: &str,
            _: bool,
        ) -> Result<crate::domain::health::DeploymentReport, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn rollback(
            &self,
            _: &HostEntity,
            _: &crate::domain::host::SshProfile,
        ) -> Result<(), NodError> {
            Err(NodError::internal("not used"))
        }
    }

    fn daemon_ctx(daemon: Arc<FakeDaemon>) -> OperationsContext {
        OperationsContext::bare(".").with_daemon(daemon)
    }

    #[tokio::test]
    async fn daemon_status_returns_snapshot() {
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let output = daemon_status(&daemon_ctx(daemon.clone()), DaemonTarget::default())
            .await
            .unwrap();
        assert_eq!(output.snapshot.pid, 42);
        assert_eq!(*daemon.status_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn daemon_metrics_returns_snapshot_counters() {
        let mut current = snapshot();
        current.metrics.cycles_started = 3;
        current.metrics.cycles_finished = 2;
        current.metrics.events_emitted = 17;
        current.metrics.last_cycle_duration_ms = Some(250);
        let daemon = Arc::new(FakeDaemon::new(current));
        let output = daemon_metrics(&daemon_ctx(daemon.clone()), DaemonTarget::default())
            .await
            .unwrap();
        assert_eq!(output.metrics.cycles_started, 3);
        assert_eq!(output.metrics.cycles_finished, 2);
        assert_eq!(output.metrics.events_emitted, 17);
        assert_eq!(output.metrics.last_cycle_duration_ms, Some(250));
        assert_eq!(*daemon.status_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn trigger_maps_paused_to_refused_and_returns_outcome() {
        let mut daemon = FakeDaemon::new(snapshot());
        daemon.trigger_error = Some(DaemonControlError::Paused);
        let ctx = daemon_ctx(Arc::new(daemon));
        let error = daemon_trigger(&ctx, DaemonTarget::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "daemon.paused");
        assert_eq!(error.exit_code(), 3);

        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let output = daemon_trigger(&daemon_ctx(daemon), DaemonTarget::default())
            .await
            .unwrap();
        assert_eq!(output.outcome, TriggerOutcome::Started);
    }

    #[tokio::test]
    async fn daemon_events_validates_arguments_and_applies_defaults() {
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = daemon_ctx(daemon.clone());

        let conflict = daemon_events(
            &ctx,
            DaemonEventsInput {
                target: DaemonTarget::default(),
                after: Some(EventCursor::new("i", 1)),
                tail: Some(10),
                limit: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.body.code, "invalid_input");

        let too_big = daemon_events(
            &ctx,
            DaemonEventsInput {
                target: DaemonTarget::default(),
                after: None,
                tail: None,
                limit: Some(1001),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(too_big.body.code, "invalid_input");

        let page = daemon_events(
            &ctx,
            DaemonEventsInput {
                target: DaemonTarget::default(),
                after: None,
                tail: None,
                limit: None,
            },
        )
        .await
        .unwrap();
        assert!(page.records.is_empty());
        let recorded = daemon.events_args.lock().unwrap().clone().unwrap();
        assert_eq!(recorded.1, Some(100));
        assert_eq!(recorded.2, Some(100));
    }

    #[tokio::test]
    async fn pause_resume_reload_drain_return_typed_outputs() {
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = daemon_ctx(daemon.clone());
        assert!(
            daemon_pause(&ctx, DaemonTarget::default())
                .await
                .unwrap()
                .paused
        );
        assert!(
            !daemon_resume(&ctx, DaemonTarget::default())
                .await
                .unwrap()
                .paused
        );
        assert_eq!(
            daemon_reload(&ctx, DaemonTarget::default())
                .await
                .unwrap()
                .providers,
            3
        );
        assert!(
            daemon_drain(&ctx, DaemonTarget::default())
                .await
                .unwrap()
                .draining
        );
        assert_eq!(
            *daemon.controls.lock().unwrap(),
            vec!["pause", "resume", "reload", "drain"]
        );
    }

    fn daemon_host(name: &str, target: &str, socket: &str) -> HostEntity {
        let mut host = HostEntity::new(name, target, false);
        host.nod_config.daemon.enable = true;
        host.nod_config.daemon.socket = socket.to_string();
        host
    }

    #[tokio::test]
    async fn daemon_fleet_status_collects_per_host_results_and_overlap_warnings() {
        let app = AppContext::new(
            Arc::new(FakeEvaluator {
                hosts: vec![
                    daemon_host("atlas", "10.0.0.8", "/run/nod/daemon.sock"),
                    daemon_host("boreas", "10.0.0.9", "/run/nod/other.sock"),
                ],
            }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = OperationsContext::new(Arc::new(app), "/flake").with_daemon(daemon.clone());
        let output = daemon_fleet_status(&ctx, DaemonFleetStatusInput {})
            .await
            .unwrap();
        assert_eq!(output.daemons.len(), 2);
        assert_eq!(output.daemons[0].host, "atlas");
        assert_eq!(output.daemons[0].socket, "/run/nod/daemon.sock");
        assert_eq!(output.daemons[1].host, "boreas");
        assert_eq!(output.daemons[1].socket, "/run/nod/other.sock");
        assert!(output.daemons.iter().all(|d| d.result.is_ok()));
        assert_eq!(output.warnings.len(), 1);
        assert!(output.warnings[0].contains("overlapping scopes"));

        let mut failing = FakeDaemon::new(snapshot());
        failing.fail_host = Some("10.0.0.9".to_string());
        let ctx = OperationsContext::new(
            Arc::new(AppContext::new(
                Arc::new(FakeEvaluator {
                    hosts: vec![daemon_host("boreas", "10.0.0.9", "/run/nod/daemon.sock")],
                }),
                Arc::new(NoDeployer),
                Arc::new(NoDeployer),
            )),
            "/flake",
        )
        .with_daemon(Arc::new(failing));
        let output = daemon_fleet_status(&ctx, DaemonFleetStatusInput {})
            .await
            .unwrap();
        assert_eq!(output.daemons.len(), 1);
        assert!(output.daemons[0].result.error.is_some());
        assert_eq!(
            output.daemons[0].result.error.as_ref().unwrap().code,
            "daemon.unavailable"
        );
    }

    #[tokio::test]
    async fn daemon_fleet_status_only_queries_enabled_hosts_and_allows_empty_results() {
        let disabled = HostEntity::new("atlas", "10.0.0.8", false);
        let app = AppContext::new(
            Arc::new(FakeEvaluator {
                hosts: vec![disabled.clone()],
            }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = OperationsContext::new(Arc::new(app), "/flake").with_daemon(daemon.clone());
        let output = daemon_fleet_status(&ctx, DaemonFleetStatusInput {})
            .await
            .unwrap();
        assert!(output.daemons.is_empty());
        assert!(output.warnings.is_empty());
        assert_eq!(*daemon.status_calls.lock().unwrap(), 0);

        // An explicit --host query still works for a disabled host.
        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("atlas".to_string()),
                socket: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(*daemon.status_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn daemon_ownership_reports_declarations_and_conservative_conflicts() {
        let mut alpha = daemon_host("alpha", "10.0.0.8", "/run/nod/alpha.sock");
        alpha.nod_config.daemon.targets = vec!["web-01".to_string()];
        let mut beta = daemon_host("beta", "10.0.0.9", "/run/nod/beta.sock");
        beta.nod_config.daemon.targets = vec!["web-*".to_string()];
        let mut gamma = daemon_host("gamma", "10.0.0.10", "/run/nod/gamma.sock");
        gamma.nod_config.daemon.enable = false;
        gamma.nod_config.daemon.targets = vec!["web-01".to_string()];
        let app = AppContext::new(
            Arc::new(FakeEvaluator {
                hosts: vec![beta, gamma, alpha],
            }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let ctx = OperationsContext::new(Arc::new(app), "/flake");
        let output = daemon_ownership(&ctx, DaemonOwnershipInput {})
            .await
            .unwrap();
        let names: Vec<&str> = output.daemons.iter().map(|d| d.host.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "gamma"]);
        assert!(output.daemons[0].enable);
        assert_eq!(output.daemons[0].scope.targets, vec!["web-01".to_string()]);
        assert!(!output.daemons[2].enable);
        assert_eq!(output.conflicts.len(), 1);
        assert_eq!(output.conflicts[0].hosts, vec!["alpha", "beta"]);
        assert!(output.conflicts[0].reason.contains("may overlap"));

        // Disjoint exact target literals produce no conflict.
        let mut left = daemon_host("left", "10.0.0.11", "/run/nod/left.sock");
        left.nod_config.daemon.targets = vec!["db-01".to_string()];
        let mut right = daemon_host("right", "10.0.0.12", "/run/nod/right.sock");
        right.nod_config.daemon.targets = vec!["web-01".to_string()];
        let app = AppContext::new(
            Arc::new(FakeEvaluator {
                hosts: vec![left, right],
            }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let ctx = OperationsContext::new(Arc::new(app), "/flake");
        let output = daemon_ownership(&ctx, DaemonOwnershipInput {})
            .await
            .unwrap();
        assert!(output.conflicts.is_empty());
    }

    #[tokio::test]
    async fn configured_daemon_socket_is_used_for_remote_and_local_targets() {
        let mut self_host = HostEntity::new("self-host", "127.0.0.1", true);
        self_host.nod_config.daemon.socket = "/run/nod/self.sock".to_string();
        let remote = daemon_host("atlas", "10.0.0.8", "/run/nod/atlas.sock");
        let expected_profile = crate::domain::host::SshProfile::for_host(&remote);
        let app = AppContext::new(
            Arc::new(FakeEvaluator {
                hosts: vec![self_host, remote],
            }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = OperationsContext::new(Arc::new(app), "/flake").with_daemon(daemon.clone());

        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("atlas".to_string()),
                socket: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            daemon.last_target.lock().unwrap().clone().unwrap(),
            ResolvedDaemonTarget::Ssh {
                host: "10.0.0.8".to_string(),
                profile: expected_profile,
                socket: "/run/nod/atlas.sock".to_string(),
            }
        );

        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("self-host".to_string()),
                socket: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            daemon.last_target.lock().unwrap().clone().unwrap(),
            ResolvedDaemonTarget::Local {
                socket: "/run/nod/self.sock".to_string()
            }
        );

        // Explicit socket overrides the configured one.
        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("atlas".to_string()),
                socket: Some("/tmp/override.sock".to_string()),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            daemon
                .last_target
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .socket(),
            "/tmp/override.sock"
        );
    }
    #[tokio::test]
    async fn local_targets_resolve_without_fleet_discovery() {
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = daemon_ctx(daemon.clone());
        let _ = daemon_status(&ctx, DaemonTarget::default()).await.unwrap();
        assert_eq!(
            daemon.last_target.lock().unwrap().clone().unwrap(),
            ResolvedDaemonTarget::Local {
                socket: "/run/nod/daemon.sock".to_string()
            }
        );

        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: None,
                socket: Some("/tmp/custom.sock".to_string()),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            daemon.last_target.lock().unwrap().clone().unwrap(),
            ResolvedDaemonTarget::Local {
                socket: "/tmp/custom.sock".to_string()
            }
        );
    }

    #[tokio::test]
    async fn remote_targets_resolve_through_the_fleet_profile() {
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let expected_profile = crate::domain::host::SshProfile::for_host(&host);
        let app = AppContext::new(
            Arc::new(FakeEvaluator { hosts: vec![host] }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = OperationsContext::new(Arc::new(app), "/flake").with_daemon(daemon.clone());
        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("atlas".to_string()),
                socket: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            daemon.last_target.lock().unwrap().clone().unwrap(),
            ResolvedDaemonTarget::Ssh {
                host: "10.0.0.8".to_string(),
                profile: expected_profile,
                socket: "/run/nod/daemon.sock".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn local_fleet_hosts_resolve_locally_and_unknown_hosts_are_not_found() {
        let app = AppContext::new(
            Arc::new(FakeEvaluator {
                hosts: vec![HostEntity::new("self-host", "127.0.0.1", true)],
            }),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = OperationsContext::new(Arc::new(app), "/flake").with_daemon(daemon.clone());
        let _ = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("self-host".to_string()),
                socket: None,
            },
        )
        .await
        .unwrap();
        assert!(daemon
            .last_target
            .lock()
            .unwrap()
            .clone()
            .unwrap()
            .is_local());

        let error = daemon_status(
            &ctx,
            DaemonTarget {
                host: Some("ghost-01".to_string()),
                socket: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.body.kind,
            crate::application::contract::ErrorKind::NotFound
        );
        assert_eq!(error.body.code, "scope.unknown_host");
        assert_eq!(error.exit_code(), 2);
    }

    #[tokio::test]
    async fn daemon_events_follow_returns_a_subscription() {
        let daemon = Arc::new(FakeDaemon::new(snapshot()));
        let ctx = daemon_ctx(daemon);
        let mut subscription = daemon_events_follow(
            &ctx,
            DaemonEventsInput {
                target: DaemonTarget::default(),
                after: None,
                tail: None,
                limit: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(subscription.subscription_id, "sub-1");
        assert_eq!(
            subscription.recv().await,
            Some(FollowItem::Closed(FollowCloseReason::Shutdown))
        );
    }
}
