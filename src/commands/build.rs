//! `nod build` command: evaluate and build a host or fleet's toplevel closure
//! (`system.build.toplevel`), optionally creating the `--out-link` symlink,
//! WITHOUT transferring or activating. Delegates to `DeployFleetUseCase`
//! (ADR-005, ADR-006 lifecycle commands, ADR-071 build placement).

use std::path::Path;
use std::sync::Arc;

use crate::application::build::DistributedBuildPlanRequest;
use crate::application::build_campaign::{
    campaign_summary, BuildCampaignCoordinator, BuildCampaignCoordinatorConfig,
};
use crate::application::build_placement::BuilderOverride;
use crate::application::build_worker::BuildNodeBinding;
use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::build::{
    build_cancel, build_plan, build_status, BuildCancelInput, BuildPlanPreviewInput,
    BuildPlanPreviewSelection, BuildStatusInput,
};
use crate::application::operations::OperationsContext;
use crate::application::selection::{DefaultScope, TargetAxes, TargetRequirement, TargetSelection};
use crate::application::use_cases::deploy_fleet::DeployFleetUseCase;
use crate::commands::output::OutputOptions;
use crate::commands::targets;
use crate::commands::wiring::Governance;
use crate::domain::build::{
    normalize_pool_selectors, BuildAuthorityPolicy, BuildCandidate, BuildPlanLimits, BuildRequest,
    BuildRequestConstraints, BuildSystemId, BuildTrustPolicy, CanonicalDigest,
    DistributedBuildMode, VerificationMode,
};
use crate::domain::errors::NodError;
use crate::domain::host::{BuilderHost, HostEntity};
use crate::domain::node_config::NodeConfig;
use crate::domain::plan::{DeploymentAction, DeploymentOptions, RolloutStrategy};
use crate::domain::time::now;

#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    target: Option<&str>,
    flake_path: Option<&Path>,
    verbose: bool,
    quiet: bool,
    tag: Option<&str>,
    role: Option<&str>,
    all: bool,
    out_link: Option<&Path>,
    builder: Option<&str>,
    concurrency: Option<usize>,
) -> Result<(), NodError> {
    let flake_path = flake_path.unwrap_or_else(|| Path::new("."));
    let concurrency = concurrency.unwrap_or(4);
    if concurrency == 0 {
        return Err(NodError::config("--concurrency must be at least 1"));
    }

    let evaluator = ctx.evaluator();
    let store = ctx.config_store()?;

    let options = DeploymentOptions {
        dry_run: false,
        concurrency,
        strategy: RolloutStrategy::Batch,
        batch_size: 0,
        fail_fast: false,
        auto_rollback: false,
        action: DeploymentAction::Build,
        verbose,
        out_link: out_link.map(|p| p.to_path_buf()),
        run_id: None,
        canary_hold_secs: 0,
        require_canary_healthy: false,
        build_max_parallel: ctx.build_config().max_parallel,
    };

    let hosts = evaluator
        .discover_hosts_degraded(flake_path, verbose)
        .await?;
    let local_hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let inventory = hosts.clone();
    let targets = targets::select(
        hosts,
        &local_hostname,
        TargetAxes {
            target,
            tag,
            role,
            all,
            scope: DefaultScope::Local,
        },
        TargetRequirement::Closure,
        "build",
    );

    if targets.is_empty() {
        return Err(TargetSelection::unmatched(
            target.unwrap_or("local"),
            tag,
            role,
        ));
    }

    // An explicit `--builder` is a whole-command choice: a typo in the flag
    // must fail the invocation, not just one target. Per-host configuration
    // (`[hosts.<name>.build].build_host` then the flake default) is resolved
    // separately for every target by the shared placement policy.
    let override_placement = match builder {
        Some(selector) => {
            let builder_host = targets::select_one(
                inventory.clone(),
                &local_hostname,
                TargetAxes {
                    target: Some(selector),
                    tag: None,
                    role: None,
                    all: false,
                    scope: DefaultScope::All,
                },
                TargetRequirement::Build,
                "build builder",
            )?;
            if builder_host.is_self {
                BuilderOverride::Local
            } else {
                BuilderOverride::Host(BuilderHost::from_host(&builder_host))
            }
        }
        None => BuilderOverride::None,
    };

    let mut staged = Vec::<HostEntity>::with_capacity(targets.len());
    for host in targets {
        staged.push(store.apply_to(host).await?);
    }

    let source_snapshot = ctx
        .evaluator()
        .resolve_source_snapshot(flake_path, "")
        .await?;
    let build_source = source_snapshot.source_path.clone();
    let use_case = DeployFleetUseCase::new(Arc::new(ctx));
    let summary = use_case
        .execute_placed(
            staged,
            &inventory,
            override_placement,
            options,
            &build_source,
        )
        .await?;

    crate::commands::report_summary(&summary, quiet)
}

/// CLI flags for distributed build/plan/status/cancel.
pub struct DistributedBuildCli<'a> {
    /// Build distributed graph across configured builders.
    pub distributed: bool,
    /// Preview plan only (no build/activation).
    pub plan_only: bool,
    /// Read campaign status.
    pub status: bool,
    /// Cancel a campaign.
    pub cancel: bool,
    /// Optional campaign id.
    pub campaign: Option<&'a str>,
    /// Verification mode override.
    pub verification: Option<&'a str>,
    /// Explicit node config path.
    pub node_config: Option<&'a Path>,
    /// Adapter id override.
    pub adapter: Option<&'a str>,
    /// Pool selectors.
    pub pool: &'a [String],
    /// Approval id for cancel.
    pub approval_id: Option<&'a str>,
    /// Cancel reason.
    pub reason: Option<&'a str>,
    /// Flake root.
    pub flake_path: &'a Path,
    /// Target selection axes.
    pub target: Option<&'a str>,
    /// Tag selector.
    pub tag: Option<&'a str>,
    /// Role selector.
    pub role: Option<&'a str>,
    /// Select all hosts.
    pub all: bool,
    /// Verbose diagnostics.
    pub verbose: bool,
    /// Quiet summary.
    pub quiet: bool,
    /// Output mode.
    pub output: &'a OutputOptions,
}

/// Executes distributed plan preview/status/cancel/build through the shared
/// catalog operations and coordinator runtime.
pub async fn execute_distributed(
    governance: &Governance,
    cli: DistributedBuildCli<'_>,
) -> Result<(), ApiError> {
    let config = match cli.node_config {
        Some(path) => crate::infrastructure::config::node_config::load(path)?,
        None => crate::commands::wiring::load_node_config(None)?,
    };
    let bound = if cli.node_config.is_some() || std::env::var_os("NOD_NODE_CONFIG").is_some() {
        governance.with_state_dir(config.state.root.clone())
    } else {
        governance.clone()
    };
    let state_dir = bound.state_dir.clone();

    if cli.status || cli.cancel {
        let app = bound.production_with_node_config(cli.flake_path, cli.node_config)?;
        let ctx = OperationsContext::new(Arc::new(app), cli.flake_path)
            .with_verbose(cli.verbose)
            .with_state_dir(state_dir);
        if cli.cancel {
            let campaign_id = cli
                .campaign
                .ok_or_else(|| ApiError::invalid_input("--cancel requires --campaign <ID>"))?;
            let report = build_cancel(
                &ctx,
                BuildCancelInput {
                    campaign_id: campaign_id.to_string(),
                    reason: cli.reason.map(str::to_string),
                    approval_id: cli.approval_id.map(str::to_string),
                },
            )
            .await?;
            if cli.output.is_machine() {
                cli.output
                    .emit_success(CapabilityId::BuildCancel.as_str(), &report)?;
            } else {
                println!(
                    "cancelled {} ({})",
                    report.campaign.campaign_id,
                    if report.cancelled {
                        "cancelled"
                    } else {
                        "not cancelled"
                    }
                );
            }
            return Ok(());
        }
        let report = build_status(
            &ctx,
            BuildStatusInput {
                campaign_id: cli.campaign.map(str::to_string),
            },
        )
        .await?;
        if cli.output.is_machine() {
            cli.output
                .emit_success(CapabilityId::BuildStatus.as_str(), &report)?;
        } else {
            for campaign in &report.campaigns {
                println!(
                    "{} {} phase={} steps={} active_leases={}",
                    campaign.campaign_id,
                    campaign.plan_hash,
                    campaign.phase.as_str(),
                    campaign.steps_total,
                    campaign.active_leases
                );
            }
        }
        return Ok(());
    }

    let (app, artifact_runtime) = if cli.plan_only {
        (
            bound.production_with_node_config(cli.flake_path, cli.node_config)?,
            None,
        )
    } else {
        bound
            .production_with_node_config_and_artifacts(cli.flake_path, cli.node_config)
            .await?
    };
    let registry = app.build_registry().ok_or_else(|| {
        ApiError::config("no distributed build adapter registry is bound in this context")
    })?;
    let adapter_label = cli
        .adapter
        .map(str::to_string)
        .or_else(|| {
            app.node_config()
                .and_then(|config| config.build.adapters.first().map(ToString::to_string))
        })
        .ok_or_else(|| {
            ApiError::config("distributed build requires [build].adapters or --adapter")
        })?;
    let adapter_id = BuildSystemId::parse(&adapter_label)
        .map_err(|error| ApiError::config(error.to_string()))?;
    let verification = match cli.verification {
        Some(value) => VerificationMode::parse(value).ok_or_else(|| {
            ApiError::invalid_input(format!("unknown verification mode `{value}`"))
        })?,
        None => app
            .node_config()
            .map(|config| config.build.default_verification)
            .unwrap_or_default(),
    };
    let mode = if cli.distributed {
        DistributedBuildMode::Required
    } else {
        DistributedBuildMode::Auto
    };
    let hosts = app
        .evaluator()
        .discover_hosts_degraded(cli.flake_path, cli.verbose)
        .await?;
    let local_hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let inventory = hosts.clone();
    let selected = targets::select(
        hosts,
        &local_hostname,
        TargetAxes {
            target: cli.target,
            tag: cli.tag,
            role: cli.role,
            all: cli.all,
            scope: DefaultScope::Local,
        },
        TargetRequirement::Closure,
        "build",
    );
    if selected.is_empty() {
        return Err(ApiError::from(TargetSelection::unmatched(
            cli.target.unwrap_or("local"),
            cli.tag,
            cli.role,
        )));
    }
    let snapshot = app
        .evaluator()
        .resolve_source_snapshot(cli.flake_path, "")
        .await?;
    let targets = selected
        .iter()
        .map(|host| {
            host.closure_attr
                .as_deref()
                .unwrap_or(host.name.as_str())
                .trim_start_matches('#')
                .to_string()
        })
        .collect::<Vec<_>>();
    let candidates = build_candidates_for_cli(&selected, &inventory, &config, &adapter_id, &app);
    let authority_node = app
        .node_keypair()
        .map(|keypair| keypair.node_id().to_hex())
        .or_else(|| config.identity.node_id.clone())
        .unwrap_or_else(|| "local".into());
    let authority_id = crate::domain::build::AuthorityId::parse(&authority_node)
        .map_err(|error| ApiError::config(format!("build authority id: {error}")))?;
    let digest = snapshot
        .digest
        .as_deref()
        .and_then(|value| CanonicalDigest::parse(value).ok());
    let source = crate::domain::build::SourcePin::pinned(
        snapshot.revision.clone(),
        digest,
        Some(format!("path:{}", snapshot.source_path.display())),
    )
    .map_err(|error| ApiError::from(NodError::from(error)))?;
    let trusted_nodes = candidates
        .iter()
        .filter_map(|candidate| candidate.node_id)
        .collect::<Vec<_>>();
    let request = DistributedBuildPlanRequest {
        request: BuildRequest {
            adapter_id,
            source,
            targets: targets
                .iter()
                .map(|target| crate::domain::build::TargetSelector::parse(target))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| ApiError::from(NodError::from(error)))?,
            verification: Some(verification),
            constraints: BuildRequestConstraints::default(),
            authority: None,
            campaign_id: cli
                .campaign
                .map(crate::domain::build::CampaignId::parse)
                .transpose()
                .map_err(|error| ApiError::from(NodError::from(error)))?,
            metadata: Default::default(),
        },
        mode,
        verification,
        planner_config: crate::domain::ports::build::BuildPlannerConfig {
            settings: config.build.adapter_settings.clone(),
        },
        pool_selectors: normalize_pool_selectors(cli.pool)
            .map_err(|error| ApiError::from(NodError::from(error)))?,
        candidates,
        trust: BuildTrustPolicy {
            trusted_builder_node_ids: trusted_nodes,
            distribution_trusted_nodes: Vec::new(),
            trust_local: true,
            allow_untrusted_verified_builders: verification != VerificationMode::TrustedBuilder,
            require_signed_outputs: true,
        },
        authority: BuildAuthorityPolicy {
            authority_id,
            scope: Vec::new(),
            tenant: config.trust.tenant.clone(),
            trust_domain: config.trust.trust_domain.clone(),
        },
        limits: BuildPlanLimits {
            max_parallel: config.build.max_parallel,
            max_retries: config.build.max_retries,
            step_timeout_ms: Some(config.build.step_timeout_secs.saturating_mul(1000)),
            lease_ttl_secs: config.build.lease_ttl_secs,
            batching: config.build.batching,
        },
        metadata: Default::default(),
    };
    let op_ctx = OperationsContext::new(Arc::new(app.clone()), cli.flake_path)
        .with_verbose(cli.verbose)
        .with_state_dir(state_dir.clone());
    // For `nod build --distributed` the CLI-only `cli_build` policy was already
    // evaluated in main; avoid evaluating the nested preview twice.
    let op_ctx = if cli.distributed && !cli.plan_only && !cli.status {
        op_ctx.with_policy(None)
    } else {
        op_ctx
    };
    let report = build_plan(&op_ctx, BuildPlanPreviewInput { request }).await?;
    if cli.output.is_machine() && (cli.plan_only || !cli.distributed) {
        cli.output
            .emit_success(CapabilityId::BuildPlan.as_str(), &report)?;
    }
    if !cli.output.is_machine() {
        match &report.selection {
            BuildPlanPreviewSelection::Distributed {
                plan_hash,
                graph_digest,
                plan,
                ..
            } => {
                println!("plan {} graph {}", plan_hash, graph_digest);
                println!(
                    "adapter {} verification {} candidates {} steps {}",
                    plan.adapter_id,
                    plan.verification.as_str(),
                    plan.candidates.len(),
                    report.steps.len()
                );
                for step in &report.steps {
                    println!(
                        "  step {} action={} outputs={}",
                        step.step_id,
                        step.action_kind,
                        step.outputs.join(",")
                    );
                }
            }
            BuildPlanPreviewSelection::Fallback { reason, .. } => {
                println!("fallback: {reason}");
            }
            BuildPlanPreviewSelection::Disabled => println!("distributed build disabled"),
        }
    }
    if cli.plan_only || !cli.distributed {
        if let Some(runtime) = artifact_runtime {
            runtime.shutdown().await;
        }
        return Ok(());
    }
    let BuildPlanPreviewSelection::Distributed { plan, graph, .. } = report.selection else {
        if let Some(runtime) = artifact_runtime {
            runtime.shutdown().await;
        }
        return Err(ApiError::config(
            "distributed build did not produce a distributable plan",
        ));
    };
    let keypair = app
        .node_keypair()
        .ok_or_else(|| ApiError::config("distributed build requires a node identity keypair"))?;
    let artifacts = app.build_artifacts().ok_or_else(|| {
        ApiError::config("distributed build requires a build artifact transfer adapter")
    })?;
    let transport = app
        .build_transport()
        .ok_or_else(|| ApiError::config("distributed build requires a build transport adapter"))?;
    let state_store = app
        .build_state_store()
        .ok_or_else(|| ApiError::config("distributed build requires a campaign state store"))?;
    let coordinator = BuildCampaignCoordinator::new(BuildCampaignCoordinatorConfig {
        keypair,
        config: config.build.clone(),
        binding: BuildNodeBinding {
            tenant: config.trust.tenant.clone(),
            trust_domain: config.trust.trust_domain.clone(),
        },
        state_store,
        lock: app.build_lock(),
        artifacts,
        transport,
        registry,
        policy: None,
        events: None,
        usage: None,
        audit: None,
    });
    let campaign_id = match cli.campaign {
        Some(raw) => crate::domain::build::CampaignId::parse(raw)
            .map_err(|error| ApiError::from(NodError::from(error)))?,
        None => crate::domain::build::CampaignId::parse(&plan.plan_id)
            .map_err(|error| ApiError::from(NodError::from(error)))?,
    };
    let state = coordinator
        .run_campaign(&campaign_id, &plan, &graph, now())
        .await?;
    let summary = campaign_summary(&state);
    if cli.output.is_machine() {
        let operation = crate::commands::cli_policy::operation_id_for_distributed_build(true);
        cli.output.emit_success(operation, &summary)?;
    } else {
        println!(
            "campaign {} phase={} steps={}",
            summary.campaign_id,
            summary.phase.as_str(),
            summary.steps_total
        );
    }
    if let Some(runtime) = artifact_runtime {
        runtime.shutdown().await;
    }
    if state.phase != crate::domain::build::BuildCampaignPhase::Completed {
        return Err(ApiError::from(NodError::build(
            crate::domain::build::BuildError::ExecutionFailed(format!(
                "campaign `{campaign_id}` finished in phase {}",
                state.phase.as_str()
            )),
        )));
    }
    Ok(())
}

fn build_candidates_for_cli(
    selected: &[HostEntity],
    inventory: &[HostEntity],
    config: &NodeConfig,
    adapter_id: &BuildSystemId,
    app: &AppContext,
) -> Vec<BuildCandidate> {
    let platform = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let mut candidates = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let local_node = app.node_keypair().map(|keypair| keypair.node_id());
    fn make_candidate(
        name: &str,
        node_id: Option<crate::domain::identity::NodeId>,
        local: bool,
        slots: u32,
        adapter_id: &BuildSystemId,
        platform: &str,
    ) -> BuildCandidate {
        BuildCandidate {
            candidate_id: crate::domain::build::CandidateId::parse(name)
                .expect("host name is a valid candidate id"),
            node_id,
            local,
            kind: Some(if local {
                "local".into()
            } else {
                "pool_host".into()
            }),
            selector: None,
            adapters: vec![adapter_id.clone()],
            platforms: vec![crate::domain::build::PlatformLabel::parse(platform)
                .expect("host platform label is valid")],
            features: Vec::new(),
            verification_modes: vec![
                VerificationMode::TrustedBuilder,
                VerificationMode::ContentAddressed,
                VerificationMode::RebuildVerify,
            ],
            isolation: vec![crate::domain::build::IsolationPolicy::Sandboxed],
            network_policies: vec![
                crate::domain::build::NetworkPolicy::None,
                crate::domain::build::NetworkPolicy::FixedOutput,
            ],
            max_slots: slots,
            metadata: Default::default(),
        }
    }
    let mut add = |name: String,
                   node_id: Option<crate::domain::identity::NodeId>,
                   local: bool,
                   slots: u32| {
        if seen.insert(name.clone()) {
            candidates.push(make_candidate(
                &name, node_id, local, slots, adapter_id, &platform,
            ));
        }
    };
    for host in inventory {
        if host.node_id.is_some() {
            add(host.name.clone(), host.node_id, false, config.build.slots);
        }
    }
    for (name, peer) in &config.peers {
        if let Ok(node_id) = peer.node_id() {
            add(name.clone(), Some(node_id), false, config.build.slots);
        }
    }
    for host in selected {
        if host.is_self {
            let node_id = host.node_id.or(local_node);
            add(host.name.clone(), node_id, true, config.build.slots);
        }
    }
    if candidates.is_empty() {
        let node_id = local_node.or_else(|| config.pinned_node_id().ok().flatten());
        let name = selected
            .first()
            .map(|host| host.name.clone())
            .unwrap_or_else(|| "local".into());
        candidates.push(make_candidate(
            &name,
            node_id,
            true,
            config.build.slots,
            adapter_id,
            &platform,
        ));
    }
    // Keep trust policy consistent: local candidate is trusted; remote
    // candidates are trusted only when explicitly configured as trust anchors
    // or peers. The CLI planner builds trust policy from these below.
    candidates.sort_by(|left, right| left.candidate_id.cmp(&right.candidate_id));
    candidates
}
