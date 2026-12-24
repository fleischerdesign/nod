//! `nod build` command: evaluate and build a host or fleet's toplevel closure
//! (`system.build.toplevel`), optionally creating the `--out-link` symlink,
//! WITHOUT transferring or activating. Delegates to `DeployFleetUseCase`
//! (ADR-005, ADR-006 lifecycle commands, ADR-071 build placement).

use std::path::Path;
use std::sync::Arc;

use crate::application::build_placement::BuilderOverride;
use crate::application::context::AppContext;
use crate::application::selection::{DefaultScope, TargetAxes, TargetRequirement, TargetSelection};
use crate::application::use_cases::deploy_fleet::DeployFleetUseCase;
use crate::commands::targets;
use crate::domain::errors::NodError;
use crate::domain::host::{BuilderHost, HostEntity};
use crate::domain::plan::{DeploymentAction, DeploymentOptions, RolloutStrategy};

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
