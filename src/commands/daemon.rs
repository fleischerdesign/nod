//! `nod daemon` command: run mode and control subcommands.
//!
//! Run mode wires the application runtime, local control server, event journal
//! and signals. Control subcommands use the catalog operations over the
//! concrete [`DaemonClient`] transport.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use colored::Colorize;
use tokio::signal::unix::{signal, SignalKind};

use crate::application::agent::AgentService;
use crate::application::approval::ApprovalService;
use crate::application::audit::AuditService;
use crate::application::context::AppContext;
use crate::application::contract::Envelope;
use crate::application::identity::IdentityService;
use crate::application::operations::daemon::{
    daemon_drain, daemon_events, daemon_events_follow, daemon_fleet_status, daemon_metrics,
    daemon_ownership, daemon_pause, daemon_reload, daemon_resume, daemon_status, daemon_trigger,
    DaemonEventsInput, DaemonFleetStatusInput, DaemonOwnershipInput, DaemonOwnershipOutput,
};
use crate::application::operations::OperationsContext;
use crate::application::pull::PullPermitRuntime;
use crate::application::release_authorization::ReleaseAuthorizationService;
use crate::application::remote_security::{AuditForwardService, RemoteSecurityService};
use crate::application::use_cases::sync_cycle;
use crate::commands::output::{write_json_line, OutputOptions};
use crate::commands::wiring;
use crate::config::options::{DaemonCommands, DaemonEndpointArgs, DaemonMetricsFormat};
use crate::domain::control::{
    DaemonTarget, FollowCloseReason as DomainCloseReason, RuntimeMetrics, RuntimeSnapshot,
};
use crate::domain::errors::NodError;
use crate::domain::event::{EventCursor, EventRecord, EventsPage};
use crate::domain::governance::PolicySet;
use crate::domain::identity::NodeId;
use crate::domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};
use crate::domain::ports::identity::IdentityStateStorePort;
use crate::domain::ports::policy_loader::PolicyLoaderPort;
use crate::domain::watch::SyncOptions;
use crate::infrastructure::control::DaemonClient;
use crate::infrastructure::identity_store::{FileIdentityStateStore, FileNodeKeyStore};
use crate::infrastructure::state::shared::ensure_state_layout;
use crate::infrastructure::state::{
    FileAgentCredentialStore, JsonlEventLog, PrivateApprovalStore, PrivateAuditStore,
    PrivateAuthorityStore, PrivatePlatformPolicyStore, PrivatePullPermitStore,
    PrivateReleaseAuthorizationStore, TokioEventBroadcast, DEFAULT_BROADCAST_CAPACITY,
};
use crate::node::daemon::{DaemonConfig, DaemonRuntime, FollowItem, SERVICE_SHUTDOWN_GRACE};
use crate::node::local_api::DaemonServer;

/// Runs the reconciler daemon until SIGTERM/SIGINT drains it.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: Option<PathBuf>,
    mut options: SyncOptions,
    reconcile_integrations: bool,
    config: Option<&Path>,
    node_config_path: Option<&Path>,
    socket: &str,
    event_notify: Option<String>,
    policy: Option<Arc<PolicySet>>,
    policy_loader: Option<Arc<dyn PolicyLoaderPort>>,
) -> Result<(), NodError> {
    // ADR-048 startup order: validate options, acquire the runtime lock (and
    // the GitOps lock only when a GitOps worker is enabled), bind and serve
    // the UDS with lifecycle `starting`, then optional workers.
    options.normalize_scope()?;
    let node_config = wiring::load_node_config(node_config_path)?;
    let gitops_enabled = options.has_scope()
        || node_config
            .gitops
            .as_ref()
            .is_some_and(|gitops| gitops.has_scope());
    if gitops_enabled {
        sync_cycle::validate_options(&options)?;
    }
    let flake_path = flake_path.or_else(|| {
        node_config
            .gitops
            .as_ref()
            .and_then(|gitops| gitops.flake_path.clone())
    });
    ensure_state_layout(&options.state_dir).map_err(|error| {
        NodError::config(format!(
            "cannot prepare state directory {}: {error}",
            options.state_dir.display()
        ))
    })?;
    let ctx = wiring::with_sync(ctx, &options.state_dir)?;
    let pull_permit_store = Arc::new(PrivatePullPermitStore::new(&options.state_dir));
    let release_authorization_store =
        Arc::new(PrivateReleaseAuthorizationStore::new(&options.state_dir));
    let ctx = ctx
        .with_pull_permit_state(pull_permit_store.clone())
        .with_release_authorization_state(release_authorization_store.clone());
    let target_hostname = hostname::get()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|_| "localhost".to_string());
    let pull_runtime = node_config
        .gitops
        .as_ref()
        .filter(|gitops| gitops.pull.enabled)
        .map(|gitops| {
            PullPermitRuntime::new(
                pull_permit_store.clone(),
                target_hostname.clone(),
                gitops.pull.actions.clone(),
            )
        });
    if node_config.is_customer_held() {
        if let Some(runtime) = &pull_runtime {
            runtime.bind_release_authorization(Arc::new(ReleaseAuthorizationService::new(
                release_authorization_store.clone(),
                target_hostname.clone(),
            )));
        }
    }
    let runtime_lock = ctx.runtime_lock()?.acquire(&options.state_dir)?;
    let gitops_lock = if gitops_enabled {
        Some(ctx.sync_lock()?.acquire(&options.state_dir)?)
    } else {
        None
    };
    let private_audit = Arc::new(PrivateAuditStore::open(&options.state_dir)?);
    let ctx = ctx.with_audit_store(private_audit.clone());

    let agent_store = Arc::new(FileAgentCredentialStore::new(&options.state_dir));
    let agent_service = Arc::new(AgentService::new(agent_store));
    let approval_store = Arc::new(PrivateApprovalStore::new(&options.state_dir));
    let approval_service = Arc::new(ApprovalService::new(approval_store.clone()));
    let identity_state_store = Arc::new(FileIdentityStateStore::for_state(&options.state_dir));
    let identity_key_path = node_config
        .identity
        .key_path
        .clone()
        .unwrap_or_else(|| node_config.state.root.join("private").join("node.key"));
    let identity_key_store = Arc::new(FileNodeKeyStore::new(identity_key_path));
    let identity_service =
        IdentityService::new(identity_key_store.clone(), identity_state_store.clone());
    let anchors = node_config.peer_trust_anchors()?;
    identity_service.configure_state(
        node_config.trust.tenant.clone(),
        node_config.trust.trust_domain.clone(),
        &anchors,
    )?;
    let mut enrolled_node = None;
    if node_config.enrollment.remote {
        if let Some(token_file) = &node_config.enrollment.token_file {
            // Fail fast on a missing, legacy or malformed token file schema;
            // signature/pin/time validation and the exchange run in the
            // background worker without blocking startup.
            crate::infrastructure::identity_store::load_remote_enrollment_token(token_file)?;
        }
    } else if let Some(token_file) = &node_config.enrollment.token_file {
        let state = identity_state_store.load()?;
        let hostname = hostname::get()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|_| "node".to_string());
        if state.enrollment.active_for_hostname(&hostname).is_none() {
            let token = crate::infrastructure::identity_store::load_enrollment_token(token_file)?;
            let pinned = node_config
                .enrollment
                .coordinator_node_id
                .as_deref()
                .or(node_config.enrollment.trust_anchor.as_deref())
                .ok_or_else(|| {
                    NodError::config(
                        "enrollment.token_file requires enrollment.coordinator_node_id or enrollment.trust_anchor",
                    )
                })?;
            let expected = NodeId::parse_hex(pinned)
                .map_err(|error| NodError::config(format!("enrollment pin: {error}")))?;
            let enrolled = identity_service.enroll_new(
                &token,
                &hostname,
                node_config.labels.clone(),
                crate::infrastructure::crypto::random_nonce()?,
                crate::domain::time::now(),
                &expected,
            )?;
            enrolled_node = Some((enrolled.node_id, hostname));
        }
    }
    let mut applied_revocation_version = None;
    if let Some(path) = &node_config.trust.revocation_file {
        let list = crate::infrastructure::identity_store::load_revocation_list(path)?;
        identity_service.apply_revocation_list(&list, crate::domain::time::now())?;
        applied_revocation_version = Some(list.version);
    }
    let capability_registry =
        crate::infrastructure::capabilities::load_capability_registry(&node_config)?;
    let node_identity = match crate::infrastructure::identity_store::load_or_generate_node_identity(
        &node_config,
    )? {
        Some(keypair) => Some(keypair),
        None if node_config.enrollment.token_file.is_some() => {
            use crate::domain::ports::identity::NodeKeyStorePort;
            identity_key_store.load()?
        }
        None => None,
    };
    let node_identity_id = node_identity.as_ref().map(|keypair| keypair.node_id());
    let node_keypair = node_identity.map(Arc::new);
    let audit_forwarder = node_keypair
        .as_ref()
        .map(|keypair| Arc::new(AuditForwardService::new(keypair.clone(), 4096)));
    let audit_service =
        Arc::new(AuditService::new(private_audit).with_forwarder(audit_forwarder.clone()));
    if let Some((node_id, hostname)) = enrolled_node {
        let principal =
            crate::domain::trust::Principal::node(node_id, node_config.trust.tenant.clone());
        let entry = crate::domain::audit::AuditEntry::new(
            hostname,
            crate::domain::audit::AuditOperation::identity(),
            "completed",
        )
        .with_detail(format!("node enrolled node_id={}", node_id.to_hex()))
        .with_actor_chain(vec![principal.clone()]);
        audit_service
            .record_principal(Some(&principal), entry)
            .await?;
    }
    if let Some(version) = applied_revocation_version {
        let entry = crate::domain::audit::AuditEntry::new(
            "local",
            crate::domain::audit::AuditOperation::identity(),
            "completed",
        )
        .with_detail(format!("revocation list applied version={version}"));
        audit_service.record_principal(None, entry).await?;
    }
    let authority_store = Arc::new(PrivateAuthorityStore::new(&options.state_dir));
    let platform_policy_store = Arc::new(PrivatePlatformPolicyStore::new(&options.state_dir));
    let remote_security = RemoteSecurityService::new(
        identity_state_store,
        authority_store,
        approval_store,
        platform_policy_store,
        Some(audit_service.clone()),
        &node_config,
    )?;
    let remote_security = if let Some(runtime) = &pull_runtime {
        remote_security.with_pull_permits(runtime.clone())
    } else {
        remote_security
    };
    let remote_security = Arc::new(remote_security);
    let policy = match remote_security.load_platform_layer(crate::domain::time::now())? {
        Some(layer) => Some(Arc::new(
            policy
                .as_deref()
                .cloned()
                .unwrap_or_default()
                .with_platform(layer),
        )),
        None => policy,
    };
    let daemon_config = DaemonConfig::new(flake_path.unwrap_or_default(), options.clone())
        .with_reconcile_integrations(reconcile_integrations || node_config.integrations.reconcile)
        .with_config_path(config.map(Path::to_path_buf))
        .with_event_notify(event_notify)
        .with_policy(policy)
        .with_policy_loader(policy_loader)
        .with_agent_service(agent_service)
        .with_approval_service(approval_service)
        .with_audit_service(audit_service)
        .with_node_config(node_config)
        .with_capability_registry(capability_registry)
        .with_node_identity(node_identity_id)
        .with_node_keypair(node_keypair)
        .with_remote_security(Some(remote_security))
        .with_audit_forwarder(audit_forwarder)
        .with_pull_runtime(pull_runtime);
    let event_log = Arc::new(JsonlEventLog::new(&options.state_dir));
    let broadcast = Arc::new(TokioEventBroadcast::new(DEFAULT_BROADCAST_CAPACITY));
    let runtime = DaemonRuntime::new(ctx, daemon_config, event_log, broadcast);
    let handle = runtime.handle();

    let server = DaemonServer::bind(socket, handle.clone()).await?;

    let mut hangup = signal(SignalKind::hangup())
        .map_err(|error| NodError::config(format!("cannot watch SIGHUP: {error}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|error| NodError::config(format!("cannot watch SIGTERM: {error}")))?;
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|error| NodError::config(format!("cannot watch SIGINT: {error}")))?;

    let signal_handle = handle.clone();
    let signal_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = hangup.recv() => {
                    let _ = signal_handle.request_reload();
                }
                _ = terminate.recv() => {
                    let _ = signal_handle.shutdown(SERVICE_SHUTDOWN_GRACE).await;
                    break;
                }
                _ = interrupt.recv() => {
                    let _ = signal_handle.shutdown(SERVICE_SHUTDOWN_GRACE).await;
                    break;
                }
            }
        }
    });

    let result = runtime
        .run_prepared(&runtime_lock, gitops_lock.as_ref())
        .await;
    server.shutdown().await;
    drop(gitops_lock);
    drop(runtime_lock);
    signal_task.abort();
    result
}

/// Runs one daemon control subcommand.
pub async fn execute_subcommand(
    ctx: AppContext,
    flake_path: &Path,
    command: DaemonCommands,
    output: &OutputOptions,
) -> Result<(), crate::application::contract::ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_verbose(output.verbose)
        .with_daemon(Arc::new(DaemonClient::from_env()) as Arc<dyn DaemonControlPort>);

    match command {
        DaemonCommands::Status { endpoint, all } => {
            if all && endpoint.host.is_some() {
                return Err(crate::application::contract::ApiError::invalid_input(
                    "--host and --all are mutually exclusive",
                ));
            }
            if all {
                let result = daemon_fleet_status(&op_ctx, DaemonFleetStatusInput {}).await?;
                if output.is_machine() {
                    output.emit_success(
                        crate::application::catalog::CapabilityId::DaemonFleetStatus.as_str(),
                        &result,
                    )?;
                } else {
                    render_fleet_status(&result);
                }
                return Ok(());
            }
            let target = endpoint_target(&endpoint);
            let result = daemon_status(&op_ctx, target).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonStatus.as_str(),
                    &result,
                )?;
            } else {
                render_status(&result.snapshot);
            }
            Ok(())
        }
        DaemonCommands::Metrics { endpoint, format } => {
            let result = daemon_metrics(&op_ctx, endpoint_target(&endpoint)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonMetrics.as_str(),
                    &result,
                )?;
            } else if matches!(format, DaemonMetricsFormat::Json) {
                write_json_line(&Envelope::success("daemon_metrics", &result))?;
            } else {
                print!("{}", metrics_prometheus(&result.metrics));
            }
            Ok(())
        }
        DaemonCommands::Ownership { endpoint: _ } => {
            let result = daemon_ownership(&op_ctx, DaemonOwnershipInput {}).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonOwnership.as_str(),
                    &result,
                )?;
            } else {
                render_ownership(&result);
            }
            Ok(())
        }
        DaemonCommands::Events {
            endpoint,
            after,
            tail,
            limit,
            follow,
        } => {
            let after_cursor = match after.as_deref() {
                Some(cursor) => Some(EventCursor::parse(cursor).map_err(|error| {
                    crate::application::contract::ApiError::invalid_input(error.to_string())
                })?),
                None => None,
            };
            let target = endpoint_target(&endpoint);
            if follow {
                if tail.is_some() || limit.is_some() {
                    return Err(crate::application::contract::ApiError::invalid_input(
                        "--tail and --limit cannot be combined with --follow",
                    ));
                }
                let input = DaemonEventsInput {
                    target,
                    after: after_cursor,
                    tail: None,
                    limit: None,
                };
                let mut subscription = daemon_events_follow(&op_ctx, input).await?;
                let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
                loop {
                    tokio::select! {
                        _ = &mut ctrl_c => {
                            return Ok(());
                        }
                        item = subscription.recv() => match item {
                            Some(FollowItem::Event(record)) => {
                                if output.is_json_stream() {
                                    output.emit_stream_event(&record)?;
                                } else {
                                    render_event_record(&record);
                                }
                            }
                            Some(FollowItem::Closed(DomainCloseReason::Shutdown)) => {
                                return Ok(());
                            }
                            Some(FollowItem::Closed(DomainCloseReason::Lagged)) => {
                                return Err(crate::application::contract::ApiError::from(
                                    DaemonControlError::SubscriptionLagged,
                                ));
                            }
                            None => return Ok(()),
                        }
                    }
                }
            }
            let input = DaemonEventsInput {
                target,
                after: after_cursor,
                tail,
                limit,
            };
            let page = daemon_events(&op_ctx, input).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonEvents.as_str(),
                    &page,
                )?;
            } else {
                render_events_page(&page);
            }
            Ok(())
        }
        DaemonCommands::Trigger { endpoint } => {
            let result = daemon_trigger(&op_ctx, endpoint_target(&endpoint)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonTrigger.as_str(),
                    &result,
                )?;
            } else {
                println!(
                    "{} Trigger {}",
                    "→".cyan(),
                    match result.outcome {
                        crate::domain::control::TriggerOutcome::Started => "started a sweep",
                        crate::domain::control::TriggerOutcome::Queued =>
                            "queued behind the active activity",
                    }
                );
            }
            Ok(())
        }
        DaemonCommands::Pause { endpoint } => {
            let result = daemon_pause(&op_ctx, endpoint_target(&endpoint)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonPause.as_str(),
                    &result,
                )?;
            } else {
                println!("{} Daemon paused.", "✓".green());
            }
            Ok(())
        }
        DaemonCommands::Resume { endpoint } => {
            let result = daemon_resume(&op_ctx, endpoint_target(&endpoint)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonResume.as_str(),
                    &result,
                )?;
            } else {
                println!("{} Daemon resumed.", "✓".green());
            }
            Ok(())
        }
        DaemonCommands::Reload { endpoint } => {
            let result = daemon_reload(&op_ctx, endpoint_target(&endpoint)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonReload.as_str(),
                    &result,
                )?;
            } else {
                println!(
                    "{} Reloaded {} integration(s).",
                    "✓".green(),
                    result.integrations
                );
            }
            Ok(())
        }
        DaemonCommands::Drain { endpoint } => {
            let result = daemon_drain(&op_ctx, endpoint_target(&endpoint)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::CapabilityId::DaemonDrain.as_str(),
                    &result,
                )?;
            } else {
                println!("{} Daemon draining.", "→".cyan());
            }
            Ok(())
        }
    }
}

fn endpoint_target(endpoint: &DaemonEndpointArgs) -> DaemonTarget {
    DaemonTarget {
        host: endpoint.host.clone(),
        socket: endpoint.socket.clone(),
    }
}

fn render_event_record(record: &EventRecord) {
    let data = serde_json::to_value(&record.event)
        .ok()
        .and_then(|value| value.get("data").cloned())
        .unwrap_or(serde_json::Value::Null);
    println!(
        "{} {} {} {}",
        record.seq,
        record.at.to_rfc3339(),
        record.event.kind().bold(),
        data
    );
}

fn render_events_page(page: &EventsPage) {
    for record in &page.records {
        render_event_record(record);
    }
    if let Some(next) = &page.next_cursor {
        println!("next cursor: {next}");
    }
    if let Some(latest) = &page.latest_cursor {
        println!("latest cursor: {latest}");
    }
    if page.truncated {
        println!("(truncated)");
    }
}

fn render_status(snapshot: &RuntimeSnapshot) {
    println!(
        "{} {} (pid {}, version {})",
        "Daemon".bold(),
        snapshot.instance_id,
        snapshot.pid,
        snapshot.version
    );
    println!(
        "  lifecycle: {}  paused: {}  activity: {}",
        format!("{:?}", snapshot.lifecycle).to_lowercase(),
        snapshot.paused,
        render_activity(&snapshot.activity)
    );
    println!(
        "  repo: {}  branch: {}  flake: {}  state: {}",
        snapshot.repo.as_deref().unwrap_or("-"),
        snapshot.branch.as_deref().unwrap_or("-"),
        snapshot.flake_path.as_deref().unwrap_or("-"),
        snapshot.state_dir
    );
    println!(
        "  workers: gitops={} integrations={} pull={} build={}",
        snapshot.workers.gitops,
        snapshot.workers.integrations,
        snapshot.workers.pull,
        snapshot.workers.build
    );
    if let Some(build) = &snapshot.build {
        println!(
            "  build: active_campaigns={} active_leases={} active_steps={} queue_depth={} active_slots={}/{}",
            build.active_campaigns,
            build.active_leases,
            build.active_steps,
            build.queue_depth,
            build.active_slots,
            build.total_slots
        );
        if let Some(worker) = &build.worker {
            println!(
                "    builder: slots={} active_slots={} active_leases={} unacked_results={}",
                worker.slots, worker.active_slots, worker.active_leases, worker.unacked_results
            );
        }
        if let Some(campaign_id) = &build.campaign_id {
            println!(
                "    campaign: id={} phase={} verification={} plan_hash={} graph_digest={}",
                campaign_id,
                build.campaign_phase.as_deref().unwrap_or("-"),
                build.verification.as_deref().unwrap_or("-"),
                build.plan_hash.as_deref().unwrap_or("-"),
                build.graph_digest.as_deref().unwrap_or("-")
            );
        }
    }
    let capabilities = if snapshot.node_descriptor.capabilities.is_empty() {
        "-".to_string()
    } else {
        snapshot
            .node_descriptor
            .capabilities
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>()
            .join(",")
    };
    println!(
        "  node: {}  trust_domain: {}  capabilities: {}",
        if snapshot.node_descriptor.node_id.is_empty() {
            "-"
        } else {
            snapshot.node_descriptor.node_id.as_str()
        },
        snapshot
            .node_descriptor
            .trust_domain
            .as_deref()
            .unwrap_or("-"),
        capabilities
    );
    for transport in &snapshot.node_descriptor.transports {
        println!(
            "  transport: {} ready={} address={} relays={}",
            transport.transport,
            transport.ready,
            transport.address.as_deref().unwrap_or("-"),
            transport.relay_mode.as_deref().unwrap_or("-")
        );
    }
    if let Some(schedule) = &snapshot.schedule {
        println!(
            "  schedule: interval {}s  gate {}s  next sweep {}  next gate {}",
            schedule.interval_secs,
            schedule.gate_interval_secs,
            schedule
                .next_sweep_at
                .map(|value| value.to_rfc3339())
                .unwrap_or_else(|| "-".to_string()),
            schedule
                .next_gate_at
                .map(|value| value.to_rfc3339())
                .unwrap_or_else(|| "-".to_string())
        );
        if let Some(backoff) = schedule.backoff_until {
            println!(
                "  backoff until {} (rev {})",
                backoff.to_rfc3339(),
                schedule.backoff_rev.as_deref().unwrap_or("-")
            );
        }
    }
    if !snapshot.integrations.is_empty() {
        println!("  integrations:");
        for integration in &snapshot.integrations {
            println!(
                "    {} order={:?} apply={} interval={}s failures={} running={} revision={} plan_hash={} next={}",
                integration.integration,
                integration.order,
                integration.apply,
                integration.interval_secs,
                integration.failures,
                integration.running,
                integration.revision,
                integration.plan_hash.as_deref().unwrap_or("-"),
                integration.next_run_at.to_rfc3339()
            );
        }
    }
    if let Some(rollout) = &snapshot.rollout {
        if !rollout.integrations.is_empty() {
            println!("  rollout integrations:");
            for node in &rollout.integrations {
                println!(
                    "    {} phase={:?} state={:?} revision={} plan_hash={}{}",
                    node.name,
                    node.phase,
                    node.state,
                    node.revision,
                    node.plan_hash.as_deref().unwrap_or("-"),
                    node.detail
                        .as_ref()
                        .map(|detail| format!(" detail={detail}"))
                        .unwrap_or_default()
                );
            }
        }
    }
    if let Some(cycle) = &snapshot.last_cycle {
        println!(
            "  last cycle: {} trigger={:?} finished={} applied={}",
            cycle.cycle_id,
            cycle.trigger,
            cycle.finished_at.to_rfc3339(),
            cycle.report.applied
        );
    }
    if let Some(trigger) = snapshot.pending_trigger {
        println!("  pending trigger: {:?}", trigger);
    }
    if let Some(gate) = &snapshot.last_gate {
        println!(
            "  last gate: {} at {}",
            gate.head,
            gate.observed_at.to_rfc3339()
        );
    }
}

fn render_activity(activity: &crate::domain::control::Activity) -> String {
    use crate::domain::control::Activity;
    match activity {
        Activity::Idle => "idle".to_string(),
        Activity::Sweep {
            started_at,
            trigger,
            cycle_id,
            hosts,
        } => {
            let host_summary: Vec<String> = hosts
                .iter()
                .map(|host| format!("{}={:?}", host.host, host.state))
                .collect();
            format!(
                "sweep trigger={:?} started={} cycle={} hosts=[{}]",
                trigger,
                started_at.to_rfc3339(),
                cycle_id.as_ref().map(|id| id.as_str()).unwrap_or("-"),
                host_summary.join(", ")
            )
        }
        Activity::Integration {
            integration,
            order,
            started_at,
        } => format!(
            "integration={} order={:?} started={}",
            integration,
            order,
            started_at.to_rfc3339()
        ),
        Activity::Gate { started_at } => format!("gate started={}", started_at.to_rfc3339()),
        Activity::Reload { started_at } => format!("reload started={}", started_at.to_rfc3339()),
    }
}

fn render_fleet_status(output: &crate::application::operations::daemon::DaemonFleetStatusOutput) {
    for daemon in &output.daemons {
        match &daemon.result.snapshot {
            Some(snapshot) => {
                println!(
                    "{} {} (socket {}) lifecycle={} activity={}",
                    "✓".green(),
                    daemon.host,
                    daemon.socket,
                    format!("{:?}", snapshot.lifecycle).to_lowercase(),
                    render_activity(&snapshot.activity)
                );
            }
            None => {
                let error = daemon
                    .result
                    .error
                    .as_ref()
                    .map(|error| format!("{}: {}", error.code, error.message))
                    .unwrap_or_else(|| "unknown error".to_string());
                println!(
                    "{} {} (socket {}) {}",
                    "✗".red(),
                    daemon.host,
                    daemon.socket,
                    error
                );
            }
        }
    }
    for warning in &output.warnings {
        println!("{} {}", "!".yellow(), warning);
    }
}

fn render_ownership(output: &DaemonOwnershipOutput) {
    if output.daemons.is_empty() {
        println!("No declared daemons.");
    }
    for daemon in &output.daemons {
        let self_marker = if daemon.is_self { " (self)" } else { "" };
        let state = if daemon.enable {
            "enabled".green().to_string()
        } else {
            "disabled".to_string()
        };
        println!(
            "{} {}{} socket={} scope={}",
            state,
            daemon.host,
            self_marker,
            daemon.socket,
            daemon
                .scope
                .as_ref()
                .map(render_scope)
                .unwrap_or_else(|| "-".to_string())
        );
    }
    if output.conflicts.is_empty() {
        println!("{} No ownership conflicts.", "✓".green());
    } else {
        for conflict in &output.conflicts {
            println!(
                "{} {}: {}",
                "!".yellow(),
                conflict.hosts.join(" <-> "),
                conflict.reason
            );
        }
    }
}

fn render_scope(scope: &crate::domain::control::ScopeSummary) -> String {
    let mut parts = Vec::new();
    if scope.all {
        parts.push("all".to_string());
    }
    if !scope.targets.is_empty() {
        parts.push(format!("targets=[{}]", scope.targets.join(", ")));
    }
    if let Some(tag) = &scope.tag {
        parts.push(format!("tag={tag}"));
    }
    if let Some(role) = &scope.role {
        parts.push(format!("role={role}"));
    }
    if parts.is_empty() {
        "any".to_string()
    } else {
        parts.join(" ")
    }
}

fn metrics_prometheus(metrics: &RuntimeMetrics) -> String {
    let mut out = String::new();
    let counters = [
        (
            "nod_cycles_started_total",
            "Reconciliation cycles started.",
            metrics.cycles_started,
        ),
        (
            "nod_cycles_finished_total",
            "Reconciliation cycles finished.",
            metrics.cycles_finished,
        ),
        (
            "nod_cycles_failed_total",
            "Reconciliation cycles that failed.",
            metrics.cycles_failed,
        ),
        (
            "nod_hosts_deployed_total",
            "Hosts deployed by reconciliation cycles.",
            metrics.hosts_deployed,
        ),
        (
            "nod_hosts_rolled_back_total",
            "Hosts rolled back during reconciliation cycles.",
            metrics.hosts_rolled_back,
        ),
        (
            "nod_hosts_failed_total",
            "Hosts that failed during reconciliation cycles.",
            metrics.hosts_failed,
        ),
        (
            "nod_hosts_unreachable_total",
            "Hosts that were unreachable during reconciliation cycles.",
            metrics.hosts_unreachable,
        ),
        (
            "nod_integration_runs_total",
            "Integration runs finished.",
            metrics.integration_runs,
        ),
        (
            "nod_integration_failures_total",
            "Integration runs that failed.",
            metrics.integration_failures,
        ),
        (
            "nod_gate_checks_total",
            "Gate checks completed.",
            metrics.gate_checks,
        ),
        (
            "nod_gate_failures_total",
            "Gate checks that failed.",
            metrics.gate_failures,
        ),
        (
            "nod_events_emitted_total",
            "Events emitted by this daemon instance.",
            metrics.events_emitted,
        ),
        (
            "nod_permits_sent_total",
            "Pull permits sent by this daemon's GitOps worker.",
            metrics.permits_sent,
        ),
        (
            "nod_permits_accepted_total",
            "Pull permits accepted by this daemon as a target.",
            metrics.permits_accepted,
        ),
        (
            "nod_permits_rejected_total",
            "Pull permits rejected by this daemon as a target.",
            metrics.permits_rejected,
        ),
        (
            "nod_permits_executed_total",
            "Pull permits executed successfully by this daemon as a target.",
            metrics.permits_executed,
        ),
        (
            "nod_permits_failed_total",
            "Pull permits that failed execution on this daemon as a target.",
            metrics.permits_failed,
        ),
        (
            "nod_boot_fallback_total",
            "Boot assessment fallbacks to an older generation.",
            metrics.boot_fallbacks,
        ),
        (
            "nod_rollout_resumes_total",
            "Interrupted rollouts resumed from persisted state.",
            metrics.rollout_resumes,
        ),
        (
            "nod_rollout_resets_total",
            "Interrupted rollouts reset or aborted because state or plan changed.",
            metrics.rollout_resets,
        ),
        (
            "nod_build_campaigns_planned_total",
            "Distributed build campaigns planned.",
            metrics.build_campaigns_planned,
        ),
        (
            "nod_build_campaigns_started_total",
            "Distributed build campaigns started.",
            metrics.build_campaigns_started,
        ),
        (
            "nod_build_campaigns_resumed_total",
            "Distributed build campaigns resumed.",
            metrics.build_campaigns_resumed,
        ),
        (
            "nod_build_campaigns_completed_total",
            "Distributed build campaigns completed.",
            metrics.build_campaigns_completed,
        ),
        (
            "nod_build_campaigns_failed_total",
            "Distributed build campaigns failed.",
            metrics.build_campaigns_failed,
        ),
        (
            "nod_build_campaigns_cancelled_total",
            "Distributed build campaigns cancelled.",
            metrics.build_campaigns_cancelled,
        ),
        (
            "nod_build_leases_issued_total",
            "Distributed build leases issued.",
            metrics.build_leases_issued,
        ),
        (
            "nod_build_leases_accepted_total",
            "Distributed build leases accepted.",
            metrics.build_leases_accepted,
        ),
        (
            "nod_build_leases_rejected_total",
            "Distributed build leases rejected.",
            metrics.build_leases_rejected,
        ),
        (
            "nod_build_leases_expired_total",
            "Distributed build leases expired.",
            metrics.build_leases_expired,
        ),
        (
            "nod_build_leases_cancelled_total",
            "Distributed build leases cancelled.",
            metrics.build_leases_cancelled,
        ),
        (
            "nod_build_steps_completed_total",
            "Distributed build steps completed.",
            metrics.build_steps_completed,
        ),
        (
            "nod_build_steps_failed_total",
            "Distributed build steps failed.",
            metrics.build_steps_failed,
        ),
        (
            "nod_build_steps_cached_total",
            "Distributed build steps served from verified cache.",
            metrics.build_steps_cached,
        ),
        (
            "nod_build_steps_verified_total",
            "Distributed build steps verified.",
            metrics.build_steps_verified,
        ),
        (
            "nod_build_retries_total",
            "Distributed build step retries.",
            metrics.build_retries,
        ),
        (
            "nod_build_fallbacks_total",
            "Distributed build deterministic fallbacks.",
            metrics.build_fallbacks,
        ),
        (
            "nod_build_verification_failures_total",
            "Distributed build verification failures.",
            metrics.build_verification_failures,
        ),
        (
            "nod_build_bytes_in_total",
            "Bytes transferred into build steps.",
            metrics.build_bytes_in,
        ),
        (
            "nod_build_bytes_out_total",
            "Bytes transferred out of build steps.",
            metrics.build_bytes_out,
        ),
        (
            "nod_enrollment_requests_total",
            "Coordinator enrollment requests that passed request-field bounds.",
            metrics.enrollment.requests_total,
        ),
        (
            "nod_enrollment_requests_rejected_total",
            "Coordinator enrollment requests rejected.",
            metrics.enrollment.requests_rejected_total,
        ),
        (
            "nod_enrollment_idempotent_retries_total",
            "Coordinator enrollment idempotent retry responses.",
            metrics.enrollment.idempotent_retries_total,
        ),
        (
            "nod_enrollment_rate_limited_total",
            "Coordinator enrollment requests rejected by rate limiting.",
            metrics.enrollment.rate_limited_total,
        ),
        (
            "nod_enrollment_registry_lock_timeouts_total",
            "Coordinator enrollment registry lock timeouts.",
            metrics.enrollment.registry_lock_timeouts_total,
        ),
    ];
    for (name, help, value) in counters {
        out.push_str(&format!("# HELP {name} {help}\n"));
        out.push_str(&format!("# TYPE {name} counter\n"));
        out.push_str(&format!("{name} {value}\n"));
    }
    out.push_str(
        "# HELP nod_release_authorizations_total Customer release authorizations by result.\n",
    );
    out.push_str("# TYPE nod_release_authorizations_total counter\n");
    out.push_str(&format!(
        "nod_release_authorizations_total{{result=\"accepted\"}} {}\n",
        metrics.release_authorizations_accepted
    ));
    out.push_str(&format!(
        "nod_release_authorizations_total{{result=\"rejected\"}} {}\n",
        metrics.release_authorizations_rejected
    ));
    out.push_str(
        "# HELP nod_release_authorization_highest_release Highest accepted customer release on this target.\n",
    );
    out.push_str("# TYPE nod_release_authorization_highest_release gauge\n");
    out.push_str(&format!(
        "nod_release_authorization_highest_release {}\n",
        metrics.release_authorization_highest_release
    ));
    out.push_str(
        "# HELP nod_pull_local_rollbacks_total Device-local rollback outcomes by outcome.\n",
    );
    out.push_str("# TYPE nod_pull_local_rollbacks_total counter\n");
    for (outcome, value) in [
        ("succeeded", metrics.pull_local_rollbacks.succeeded),
        ("failed", metrics.pull_local_rollbacks.failed),
        ("skipped", metrics.pull_local_rollbacks.skipped),
        (
            "rollback_unhealthy",
            metrics.pull_local_rollbacks.rollback_unhealthy,
        ),
    ] {
        out.push_str(&format!(
            "nod_pull_local_rollbacks_total{{outcome=\"{outcome}\"}} {value}\n"
        ));
    }
    out.push_str(
        "# HELP nod_pull_health_verdicts_total Post-activation health verdicts by verdict.\n",
    );
    out.push_str("# TYPE nod_pull_health_verdicts_total counter\n");
    for (verdict, value) in [
        ("healthy", metrics.pull_health_verdicts.healthy),
        ("degraded", metrics.pull_health_verdicts.degraded),
        (
            "degraded-pre-existing",
            metrics.pull_health_verdicts.degraded_pre_existing,
        ),
        (
            "pending-reboot",
            metrics.pull_health_verdicts.pending_reboot,
        ),
        ("unverified", metrics.pull_health_verdicts.unverified),
    ] {
        out.push_str(&format!(
            "nod_pull_health_verdicts_total{{verdict=\"{verdict}\"}} {value}\n"
        ));
    }
    out.push_str(
        "# HELP nod_last_cycle_duration_ms Duration of the last completed cycle in milliseconds.\n",
    );
    out.push_str("# TYPE nod_last_cycle_duration_ms gauge\n");
    out.push_str(&format!(
        "nod_last_cycle_duration_ms {}\n",
        metrics.last_cycle_duration_ms.unwrap_or(0)
    ));
    out.push_str("# HELP nod_uptime_seconds Daemon uptime in seconds.\n");
    out.push_str("# TYPE nod_uptime_seconds gauge\n");
    out.push_str(&format!("nod_uptime_seconds {}\n", metrics.uptime_secs));
    for (name, help, value) in [
        (
            "nod_build_active_leases",
            "Active distributed build leases.",
            metrics.build_active_leases,
        ),
        (
            "nod_build_active_steps",
            "Active distributed build steps.",
            metrics.build_active_steps,
        ),
        (
            "nod_build_queue_depth",
            "Distributed build queue depth.",
            metrics.build_queue_depth,
        ),
        (
            "nod_build_active_slots",
            "Active builder slots.",
            metrics.build_active_slots,
        ),
        (
            "nod_build_total_slots",
            "Configured builder slots.",
            metrics.build_total_slots,
        ),
    ] {
        out.push_str(&format!("# HELP {name} {help}\n"));
        out.push_str(&format!("# TYPE {name} gauge\n"));
        out.push_str(&format!("{name} {value}\n"));
    }
    out
}

#[cfg(test)]
mod metrics_tests {
    use super::metrics_prometheus;
    use crate::domain::control::RuntimeMetrics;

    #[test]
    fn prometheus_renders_build_counters_and_gauges() {
        let metrics = RuntimeMetrics {
            build_campaigns_planned: 1,
            build_campaigns_started: 2,
            build_campaigns_resumed: 3,
            build_campaigns_completed: 4,
            build_campaigns_failed: 5,
            build_campaigns_cancelled: 6,
            build_leases_issued: 7,
            build_leases_accepted: 8,
            build_leases_rejected: 9,
            build_leases_expired: 10,
            build_leases_cancelled: 11,
            build_steps_completed: 12,
            build_steps_failed: 13,
            build_steps_cached: 14,
            build_steps_verified: 15,
            build_retries: 16,
            build_fallbacks: 17,
            build_verification_failures: 18,
            build_bytes_in: 19,
            build_bytes_out: 20,
            build_active_leases: 21,
            build_active_steps: 22,
            build_queue_depth: 23,
            build_active_slots: 24,
            build_total_slots: 25,
            ..RuntimeMetrics::default()
        };
        let text = metrics_prometheus(&metrics);
        for expected in [
            "nod_build_campaigns_planned_total 1",
            "nod_build_campaigns_started_total 2",
            "nod_build_campaigns_resumed_total 3",
            "nod_build_campaigns_completed_total 4",
            "nod_build_campaigns_failed_total 5",
            "nod_build_campaigns_cancelled_total 6",
            "nod_build_leases_issued_total 7",
            "nod_build_leases_accepted_total 8",
            "nod_build_leases_rejected_total 9",
            "nod_build_leases_expired_total 10",
            "nod_build_leases_cancelled_total 11",
            "nod_build_steps_completed_total 12",
            "nod_build_steps_failed_total 13",
            "nod_build_steps_cached_total 14",
            "nod_build_steps_verified_total 15",
            "nod_build_retries_total 16",
            "nod_build_fallbacks_total 17",
            "nod_build_verification_failures_total 18",
            "nod_build_bytes_in_total 19",
            "nod_build_bytes_out_total 20",
            "nod_boot_fallback_total 0",
            "nod_pull_local_rollbacks_total{outcome=\"succeeded\"} 0",
            "nod_pull_health_verdicts_total{verdict=\"healthy\"} 0",
            "# TYPE nod_build_active_leases gauge\nnod_build_active_leases 21",
            "# TYPE nod_build_active_steps gauge\nnod_build_active_steps 22",
            "# TYPE nod_build_queue_depth gauge\nnod_build_queue_depth 23",
            "# TYPE nod_build_active_slots gauge\nnod_build_active_slots 24",
            "# TYPE nod_build_total_slots gauge\nnod_build_total_slots 25",
        ] {
            assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
        }
    }
}
