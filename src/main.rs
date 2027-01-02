use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use nod::application::catalog::{spec as catalog_spec, CapabilityId};
use nod::application::contract::ApiError;
use nod::application::operations::{OperationsContext, TargetScope};
use nod::commands::output::{resolve_color, OutputOptions};
use nod::commands::wiring::Governance;
use nod::config::options::{
    AuthorityCommands, Cli, Commands, ConfigCommands, DaemonCommands, IntegrationCommands,
    LogFormat, ProviderCommands, SecretCommands, StoreCommands, SyncArgs, SyncCommand, TargetArgs,
};
use nod::domain::node_config::NodeConfig;
use nod::domain::watch::SyncOptions;
use nod::infrastructure::config::toml_config::effective_flake;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let operation = nod::commands::cli_policy::operation_id(&cli.command);

    let color_enabled = resolve_color(cli.color);
    colored::control::set_override(color_enabled);
    nod::telemetry::init_tracing_with(cli.log_format == LogFormat::Json, color_enabled);

    let output = match OutputOptions::from_flags(
        cli.json,
        cli.json_stream,
        cli.color,
        cli.log_format,
        cli.verbose,
        cli.quiet,
    ) {
        Ok(output) => output,
        Err(error) => {
            let fallback = OutputOptions::from_flags(
                cli.json,
                false,
                cli.color,
                cli.log_format,
                cli.verbose,
                cli.quiet,
            )
            .unwrap_or_else(|_| OutputOptions::human());
            let _ = fallback.emit_error(operation, &error);
            return std::process::ExitCode::from(error.exit_code());
        }
    };

    if let Err(error) = validate_machine_output(&cli.command, &output, operation) {
        let _ = output.emit_error(operation, &error);
        return std::process::ExitCode::from(error.exit_code());
    }

    let mcp_flake = match &cli.command {
        Commands::Mcp { flake, .. } => match effective_flake(Path::new(flake), Path::new(".")) {
            Ok(flake_path) => Some(flake_path),
            Err(error) => {
                let error = ApiError::from(error);
                let _ = output.emit_error(operation, &error);
                return std::process::ExitCode::from(error.exit_code());
            }
        },
        _ => None,
    };
    let governance = match &cli.command {
        Commands::Mcp { .. } => {
            let search_start = mcp_flake.as_deref().unwrap_or_else(|| Path::new("."));
            Governance::load_from(cli.policy.as_deref(), search_start)
        }
        _ => Governance::load(cli.policy.as_deref()),
    };
    let governance = match governance {
        Ok(governance) => governance,
        Err(error) => {
            let error = ApiError::from(error);
            let _ = output.emit_error(operation, &error);
            return std::process::ExitCode::from(error.exit_code());
        }
    };
    let resolve_token = !matches!(cli.command, Commands::Mcp { .. })
        && !matches!(cli.command, Commands::Daemon { command: None, .. });
    let governance = if resolve_token {
        match nod::commands::wiring::resolve_agent_actor(governance).await {
            Ok(governance) => governance,
            Err(error) => {
                let _ = output.emit_error(operation, &error);
                return std::process::ExitCode::from(error.exit_code());
            }
        }
    } else {
        governance
    };

    tracing::debug!(operation, "running nod command");

    let cli_policy = match nod::commands::cli_policy::authorize_command(&governance, &cli.command) {
        Ok(class) => class,
        Err(error) => {
            let _ = output.emit_error(operation, &error);
            return std::process::ExitCode::from(error.exit_code());
        }
    };
    let result = run(cli, &output, &governance, mcp_flake).await;
    governance.shutdown().await;
    let outcome = if result.is_ok() {
        "completed"
    } else {
        "failed"
    };
    let audit_result =
        nod::commands::cli_policy::audit_cli_command(&governance, cli_policy, outcome).await;
    match (result, audit_result) {
        (Ok(code), Ok(())) => std::process::ExitCode::from(code),
        (Ok(_), Err(error)) => {
            let _ = output.emit_error(operation, &error);
            std::process::ExitCode::from(error.exit_code())
        }
        (Err(error), Ok(())) => {
            let _ = output.emit_error(operation, &error);
            std::process::ExitCode::from(error.exit_code())
        }
        (Err(error), Err(audit_error)) => {
            tracing::warn!(%audit_error, "failed to record CLI audit entry");
            let _ = output.emit_error(operation, &error);
            std::process::ExitCode::from(error.exit_code())
        }
    }
}

fn validate_machine_output(
    command: &Commands,
    output: &OutputOptions,
    operation: &str,
) -> Result<(), ApiError> {
    if !output.is_machine() {
        return Ok(());
    }
    if !command_supports_machine(command) {
        return Err(ApiError::invalid_input(format!(
            "command '{}' does not support --json/--json-stream",
            operation
        )));
    }
    let follow = matches!(
        command,
        Commands::Daemon {
            command: Some(DaemonCommands::Events { follow: true, .. }),
            ..
        }
    );
    if follow {
        if output.is_json() {
            return Err(ApiError::invalid_input(
                "--json is not supported with daemon events --follow; use --json-stream",
            ));
        }
        if output.is_json_stream() {
            return Ok(());
        }
    }
    if output.is_json_stream() {
        let streaming = operation
            .parse::<CapabilityId>()
            .map(|id| catalog_spec(id).streaming_events)
            .unwrap_or(false);
        if !streaming {
            return Err(ApiError::invalid_input(format!(
                "operation '{operation}' does not emit streaming events; --json-stream is not allowed"
            )));
        }
    }
    Ok(())
}

fn command_supports_machine(command: &Commands) -> bool {
    match command {
        Commands::Check { .. }
        | Commands::Dashboard { .. }
        | Commands::Reboot { .. }
        | Commands::Graph { .. }
        | Commands::Export { .. }
        | Commands::Init { .. }
        | Commands::Watch { .. }
        | Commands::Mcp { .. } => false,
        Commands::Daemon { .. } => true,
        Commands::Provider { .. } => false,
        _ => true,
    }
}

async fn run(
    cli: Cli,
    output: &OutputOptions,
    governance: &Governance,
    mcp_flake: Option<PathBuf>,
) -> Result<u8, ApiError> {
    let verbose = output.verbose;
    let quiet = output.quiet;
    match cli.command {
        Commands::Capabilities => {
            let features = nod::commands::wiring::load_feature_set(Path::new("."))?;
            let ctx = governance
                .operations(Path::new("."))
                .with_features(features);
            nod::commands::capabilities::execute(ctx, output).await?;
        }
        Commands::Mcp { flake, read_only } => {
            let flake_path = match mcp_flake {
                Some(path) => path,
                None => effective_flake(Path::new(&flake), Path::new("."))?,
            };
            nod::commands::mcp::execute_with_governance(
                &flake_path,
                read_only,
                Some(governance.clone()),
            )
            .await?;
        }
        Commands::Approve {
            capability,
            plan_hash,
            proposal_digest,
            ttl,
            request,
            socket,
            state_dir,
        } => {
            nod::commands::approve::execute_approve(
                governance.policy.clone(),
                capability,
                plan_hash.or(proposal_digest),
                ttl,
                request,
                socket,
                state_dir,
                output,
            )
            .await?;
        }
        Commands::Approvals { socket, state_dir } => {
            nod::commands::approve::execute_list(
                governance.policy.clone(),
                socket,
                state_dir,
                output,
            )
            .await?;
        }
        Commands::Agent { command } => {
            nod::commands::agent::execute(command, output).await?;
        }
        Commands::Switch {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
            dry_run,
            concurrency,
            strategy,
            batch_size,
            fail_fast,
            auto_rollback,
            on_error,
            action,
            plan_hash,
            approval_id,
            canary_hold_secs,
            require_canary_healthy,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let (ctx, artifact_runtime) = if dry_run {
                (governance.production(&flake_path)?, None)
            } else {
                governance.production_with_artifacts(&flake_path).await?
            };
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            let result = nod::commands::switch::execute(
                ctx,
                target.as_deref(),
                &flake_path,
                verbose,
                quiet,
                tag.as_deref(),
                role.as_deref(),
                all,
                dry_run,
                concurrency,
                &strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                on_error.as_deref(),
                &action,
                plan_hash.as_deref(),
                approval_id.as_deref(),
                canary_hold_secs,
                require_canary_healthy,
                output,
            )
            .await;
            if let Some(runtime) = artifact_runtime {
                runtime.shutdown().await;
            }
            result?;
        }
        Commands::Test {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
            concurrency,
            strategy,
            batch_size,
            fail_fast,
            auto_rollback,
            plan_hash,
            approval_id,
            canary_hold_secs,
            require_canary_healthy,
        } => {
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production_with_artifacts(&flake_path).await?;
            let (ctx, artifact_runtime) = ctx;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            let result = nod::commands::test::execute(
                ctx,
                target.as_deref(),
                Some(&flake_path),
                verbose,
                quiet,
                tag.as_deref(),
                role.as_deref(),
                all,
                concurrency,
                strategy.as_deref(),
                batch_size,
                fail_fast,
                auto_rollback,
                plan_hash.as_deref(),
                approval_id.as_deref(),
                canary_hold_secs,
                require_canary_healthy,
                output,
            )
            .await;
            if let Some(runtime) = artifact_runtime {
                runtime.shutdown().await;
            }
            result?;
        }
        Commands::Boot {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
            concurrency,
            strategy,
            batch_size,
            fail_fast,
            auto_rollback,
            plan_hash,
            approval_id,
            canary_hold_secs,
            require_canary_healthy,
        } => {
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production_with_artifacts(&flake_path).await?;
            let (ctx, artifact_runtime) = ctx;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            let result = nod::commands::boot::execute(
                ctx,
                target.as_deref(),
                Some(&flake_path),
                verbose,
                quiet,
                tag.as_deref(),
                role.as_deref(),
                all,
                concurrency,
                strategy.as_deref(),
                batch_size,
                fail_fast,
                auto_rollback,
                plan_hash.as_deref(),
                approval_id.as_deref(),
                canary_hold_secs,
                require_canary_healthy,
                output,
            )
            .await;
            if let Some(runtime) = artifact_runtime {
                runtime.shutdown().await;
            }
            result?;
        }
        Commands::Build {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
            builder,
            out_link,
            concurrency,
            distributed:
                nod::config::options::BuildDistributedArgs {
                    distributed,
                    plan,
                    status,
                    cancel,
                    campaign,
                    node_config,
                    verification,
                    adapter,
                    pool,
                    approval_id,
                    reason,
                },
        } => {
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            if distributed || plan || status || cancel {
                nod::commands::build::execute_distributed(
                    governance,
                    nod::commands::build::DistributedBuildCli {
                        distributed,
                        plan_only: plan,
                        status,
                        cancel,
                        campaign: campaign.as_deref(),
                        verification: verification.as_deref(),
                        node_config: node_config.as_deref(),
                        adapter: adapter.as_deref(),
                        pool: &pool,
                        approval_id: approval_id.as_deref(),
                        reason: reason.as_deref(),
                        flake_path: &flake_path,
                        target: target.as_deref(),
                        tag: tag.as_deref(),
                        role: role.as_deref(),
                        all,
                        verbose,
                        quiet,
                        output,
                    },
                )
                .await?;
            } else {
                let ctx = governance.production_with_artifacts(&flake_path).await?;
                let (ctx, artifact_runtime) = ctx;
                let result = nod::commands::build::execute(
                    ctx,
                    target.as_deref(),
                    Some(&flake_path),
                    verbose,
                    quiet,
                    tag.as_deref(),
                    role.as_deref(),
                    all,
                    out_link.as_deref(),
                    builder.as_deref(),
                    concurrency,
                )
                .await;
                if let Some(runtime) = artifact_runtime {
                    runtime.shutdown().await;
                }
                result?;
            }
        }
        Commands::Check { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            nod::commands::check::execute(&flake_path).await?;
        }
        Commands::Status {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::status::execute(
                ctx,
                &flake_path,
                output,
                verbose,
                tag.as_deref(),
                role.as_deref(),
                target.as_deref(),
                all,
            )
            .await?;
        }
        Commands::Diff {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::diff::execute(
                ctx,
                target.as_deref(),
                &flake_path,
                output,
                verbose,
                tag.as_deref(),
                role.as_deref(),
                all,
            )
            .await?;
        }
        Commands::Plan {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::plan::execute(
                ctx,
                target.as_deref(),
                &flake_path,
                output,
                verbose,
                tag.as_deref(),
                role.as_deref(),
                all,
            )
            .await?;
        }
        Commands::Rollback {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
            approval_id,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::rollback::execute(
                ctx,
                target.as_deref(),
                &flake_path,
                output,
                verbose,
                tag.as_deref(),
                role.as_deref(),
                all,
                approval_id.as_deref(),
            )
            .await?;
        }
        Commands::Drift {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            flake,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::drift::execute(
                ctx,
                &flake_path,
                output,
                verbose,
                target.as_deref(),
                tag.as_deref(),
                role.as_deref(),
                all,
            )
            .await?;
        }
        Commands::Coordinator { command } => {
            let mut ctx = governance.operations(Path::new("."));
            if let Some(state_dir) = command.state_dir() {
                ctx = ctx.with_coordinator_snapshot_store(Some(Arc::new(
                    nod::infrastructure::state::FileCoordinatorSnapshotStore::new(state_dir),
                )));
            }
            nod::commands::coordinator::execute(ctx, &command, output).await?;
        }
        Commands::Audit {
            flake,
            target,
            limit,
            verify,
            socket,
        } => {
            if verify {
                nod::commands::audit::execute_verify(socket, output).await?;
            } else {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                nod::commands::audit::execute(ctx, &flake_path, target.as_deref(), limit, output)
                    .await?;
            }
        }
        Commands::Exec {
            target,
            flake,
            tag,
            role,
            all,
            concurrency,
            fail_fast,
            approval_id,
            command,
        } => {
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::exec::execute(
                ctx,
                Some(&flake_path),
                target.as_deref(),
                tag.as_deref(),
                role.as_deref(),
                all,
                concurrency,
                fail_fast,
                approval_id,
                output,
                &command,
            )
            .await?;
        }
        Commands::Dashboard { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::dashboard::execute(Arc::new(ctx), &flake_path).await?;
        }
        Commands::Inputs { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::inputs::execute(ctx, &flake_path, output).await?;
        }
        Commands::Metadata { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::metadata::execute(ctx, &flake_path, output).await?;
        }
        Commands::Update { flake, inputs } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::update::execute(ctx, &flake_path, inputs, output).await?;
        }
        Commands::Generations { target_args, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::generations::execute(ctx, &flake_path, &target_args, verbose, output)
                .await?;
        }
        Commands::Gc {
            target_args,
            flake,
            older_than,
            keep,
            dry_run,
            concurrency,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let options = nod::domain::generation::GcOptions {
                older_than,
                keep,
                dry_run,
                concurrency,
            };
            nod::commands::gc::execute(ctx, &flake_path, &target_args, options, verbose, output)
                .await?;
        }
        Commands::Copy {
            target_args,
            flake,
            to,
            from,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let options = nod::domain::generation::CopyOptions { to, from };
            nod::commands::copy::execute(ctx, &flake_path, &target_args, options, verbose, output)
                .await?;
        }
        Commands::Eval {
            expr,
            target_args,
            flake,
            raw,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::eval::execute(
                ctx,
                &flake_path,
                &target_args,
                &expr,
                raw,
                verbose,
                output,
            )
            .await?;
        }
        Commands::Info { target_args, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            nod::commands::info::execute(ctx, &flake_path, &target_args, verbose, output).await?;
        }
        Commands::Reboot {
            target_args,
            flake,
            strategy,
            batch_size,
            concurrency,
            no_wait,
            timeout,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let strategy =
                nod::domain::plan::RolloutStrategy::parse(&strategy).ok_or_else(|| {
                    ApiError::invalid_input(format!(
                        "unknown rollout strategy '{}' (expected all, canary or batch)",
                        strategy
                    ))
                })?;
            let options = nod::application::use_cases::reboot_fleet::RebootOptions {
                strategy,
                batch_size,
                concurrency,
                wait: !no_wait,
                timeout_secs: timeout,
            };
            nod::commands::reboot::execute(ctx, &flake_path, &target_args, options, verbose)
                .await?;
        }
        Commands::Provider { command } => match command {
            ProviderCommands::List { dir } => nod::commands::provider::list(&dir).await?,
            ProviderCommands::Inspect { command } => {
                nod::commands::provider::inspect(&command).await?
            }
            ProviderCommands::Schema { command } => {
                nod::commands::provider::schema(&command).await?
            }
            ProviderCommands::Test {
                command,
                settings,
                write,
                env,
            } => nod::commands::provider::test(&command, settings.as_deref(), write, &env).await?,
        },
        Commands::Integration { command } => match command {
            IntegrationCommands::Status {
                integration,
                state_dir,
                flake,
                config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                nod::commands::integration_status::execute(
                    ctx,
                    &flake_path,
                    integration.as_deref(),
                    &state_dir,
                    config.as_deref(),
                    output,
                )
                .await?
            }
            IntegrationCommands::Plan {
                integration,
                command,
                settings,
                desired,
                protect,
                max_deletions,
                env,
                state_dir,
                flake,
                config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
                nod::commands::integration_reconcile::execute(
                    ctx,
                    &flake_path,
                    integration.as_deref(),
                    command.as_deref(),
                    settings.as_deref(),
                    desired.as_deref(),
                    false,
                    false,
                    None,
                    None,
                    &state_dir,
                    config.as_deref(),
                    &protect,
                    max_deletions,
                    &env,
                    output,
                )
                .await?
            }
            IntegrationCommands::Apply {
                integration,
                command,
                settings,
                desired,
                plan_hash,
                approval_id,
                protect,
                max_deletions,
                env,
                state_dir,
                flake,
                config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
                nod::commands::integration_reconcile::execute(
                    ctx,
                    &flake_path,
                    integration.as_deref(),
                    command.as_deref(),
                    settings.as_deref(),
                    desired.as_deref(),
                    true,
                    false,
                    plan_hash.as_deref(),
                    approval_id.as_deref(),
                    &state_dir,
                    config.as_deref(),
                    &protect,
                    max_deletions,
                    &env,
                    output,
                )
                .await?
            }
            IntegrationCommands::Rollback {
                integration,
                command,
                settings,
                approval_id,
                env,
                state_dir,
                flake,
                config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
                let _ = (&command, &settings, &env);
                nod::commands::integration_reconcile::execute(
                    ctx,
                    &flake_path,
                    Some(&integration),
                    command.as_deref(),
                    settings.as_deref(),
                    None,
                    false,
                    true,
                    None,
                    approval_id.as_deref(),
                    &state_dir,
                    config.as_deref(),
                    &[],
                    None,
                    &env,
                    output,
                )
                .await?
            }
            IntegrationCommands::Adopt {
                integration,
                command,
                settings,
                desired,
                force,
                apply,
                env,
                state_dir,
                flake,
                config,
            } => {
                nod::commands::integration_adopt::execute(
                    integration.as_deref(),
                    &state_dir,
                    command.as_deref(),
                    settings.as_deref(),
                    desired.as_deref(),
                    &force,
                    apply,
                    &env,
                    output,
                    &flake,
                    config.as_deref(),
                )
                .await?
            }
            IntegrationCommands::Check {
                integration,
                command,
                settings,
                desired,
                env,
                flake,
                config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                nod::commands::integration_check::execute(
                    ctx,
                    &flake_path,
                    integration.as_deref(),
                    command.as_deref(),
                    settings.as_deref(),
                    desired.as_deref(),
                    &env,
                    config.as_deref(),
                    output,
                )
                .await?
            }
        },
        Commands::Config {
            command:
                Some(ConfigCommands::Check {
                    flake,
                    base,
                    system,
                    paths,
                    surface,
                    raw,
                    full,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let mut parsed = Vec::with_capacity(paths.len());
            for path in &paths {
                parsed.push(nod::commands::config_path::parse_option_path(path)?);
            }
            let input = nod::application::operations::config::ConfigCheckInput {
                base: Some(base),
                surface,
                system,
                paths: parsed.iter().map(|path| path.segments().to_vec()).collect(),
                raw,
                depth: if full {
                    nod::domain::config_layer::CheckDepth::Full
                } else {
                    nod::domain::config_layer::CheckDepth::Interactive
                },
                brings,
                compare_alternatives,
            };
            let code = nod::commands::config_check::execute(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Explain {
                    option,
                    flake,
                    base,
                    system,
                    surface,
                    raw,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let parsed = nod::commands::config_path::parse_option_path(&option)?;
            let input = nod::application::operations::config::ConfigExplainInput {
                option: parsed.segments().to_vec(),
                surface,
                system,
                base,
                raw,
            };
            nod::commands::config_explain::execute(ctx, input, output).await?;
            return Ok(0);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Adopt {
                    option,
                    systems,
                    all,
                    tag,
                    role,
                    reason,
                    dry_run,
                    flake,
                    surface,
                    commit,
                    branch,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_adopt(
                ctx,
                option,
                systems,
                all,
                tag,
                role,
                reason,
                dry_run,
                surface,
                commit,
                branch,
                brings,
                compare_alternatives,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Release {
                    ids,
                    patch,
                    reason,
                    dry_run,
                    flake,
                    commit,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_handover::execute(
                ctx,
                nod::domain::config_handover::HandoverKind::Release,
                ids,
                Some(patch),
                reason,
                dry_run,
                commit,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Detach {
                    ids,
                    patch,
                    reason,
                    dry_run,
                    flake,
                    commit,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_handover::execute(
                ctx,
                nod::domain::config_handover::HandoverKind::Detach,
                ids,
                patch,
                reason,
                dry_run,
                commit,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command: Some(ConfigCommands::Set { args }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&args.flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_intent(
                ctx,
                nod::application::operations::config::ProposeOp::Set,
                args,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command: Some(ConfigCommands::Add { args }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&args.flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_intent(
                ctx,
                nod::application::operations::config::ProposeOp::Add,
                args,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command: Some(ConfigCommands::Override { args }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&args.flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_intent(
                ctx,
                nod::application::operations::config::ProposeOp::Override,
                args,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::ExcludeModule {
                    path,
                    modules_path,
                    systems,
                    all,
                    tag,
                    role,
                    reason,
                    confirm_fallout,
                    id,
                    dry_run,
                    flake,
                    surface,
                    commit,
                    branch,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_exclude_module(
                ctx,
                path,
                modules_path,
                systems,
                all,
                tag,
                role,
                reason,
                confirm_fallout,
                id,
                dry_run,
                surface,
                commit,
                branch,
                brings,
                compare_alternatives,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Remove {
                    option,
                    values,
                    keys,
                    systems,
                    all,
                    tag,
                    role,
                    freeze,
                    reason,
                    id,
                    dry_run,
                    flake,
                    surface,
                    commit,
                    branch,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_remove(
                ctx,
                option,
                values,
                keys,
                systems,
                all,
                tag,
                role,
                freeze,
                reason,
                id,
                dry_run,
                surface,
                commit,
                branch,
                brings,
                compare_alternatives,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Refresh {
                    ids,
                    reason,
                    dry_run,
                    flake,
                    surface,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_refresh(
                ctx,
                ids,
                reason,
                dry_run,
                surface,
                brings,
                compare_alternatives,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Retract {
                    id,
                    reason,
                    dry_run,
                    flake,
                    surface,
                    commit,
                    branch,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_retract(
                ctx,
                id,
                reason,
                dry_run,
                surface,
                commit,
                branch,
                brings,
                compare_alternatives,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Propose {
                    file,
                    dry_run,
                    flake,
                    surface,
                    commit,
                    branch,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let code = nod::commands::config_propose::execute_propose_file(
                ctx,
                PathBuf::from(file),
                dry_run,
                surface,
                commit,
                branch,
                brings,
                compare_alternatives,
                output,
            )
            .await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Init {
                    verify,
                    upgrade,
                    base,
                    dry_run,
                    flake,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let input = nod::application::operations::config::ConfigInitInput {
                verify,
                base,
                dry_run,
                upgrade,
            };
            let code = nod::commands::config_lifecycle::execute_init(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Commit {
                    proposal,
                    branch,
                    message,
                    reprove,
                    approval,
                    flake,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let input = nod::application::operations::config::ConfigCommitInput {
                proposal_digest: proposal,
                branch,
                message,
                reprove,
                approval_id: approval,
            };
            let code = nod::commands::config_lifecycle::execute_commit(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Undo {
                    rev,
                    reason,
                    dry_run,
                    flake,
                    brings,
                    compare_alternatives,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let input = nod::application::operations::config::ConfigProposeInput {
                changes: Vec::new(),
                reason,
                dry_run,
                surface: None,
                undo: Some(nod::application::operations::config::UndoInput {
                    commit: rev.unwrap_or_else(|| "HEAD".to_string()),
                }),
                refresh: Vec::new(),
                brings,
                compare_alternatives,
            };
            let code = nod::commands::config_lifecycle::execute_undo(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Gate {
                    base,
                    revision,
                    accept_cross_system,
                    accept_drift,
                    flake,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let input = nod::application::operations::config::ConfigGateInput {
                base,
                revision,
                accept_cross_system,
                accept_drift,
            };
            let code = nod::commands::config_gate::execute(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Export {
                    system,
                    intents,
                    out,
                    force,
                    flake,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let input = nod::application::operations::config::ConfigExportInput {
                system,
                out: out.map(|path| path.display().to_string()),
                force,
                intents,
            };
            let code = nod::commands::config_lifecycle::execute_export(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command:
                Some(ConfigCommands::Freeze {
                    reason,
                    dry_run,
                    flake,
                }),
            ..
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let app = governance.production(&flake_path)?;
            let ctx = OperationsContext::new(Arc::new(app), &flake_path).with_verbose(verbose);
            let input = nod::application::operations::config::ConfigFreezeInput { reason, dry_run };
            let code = nod::commands::config_lifecycle::execute_freeze(ctx, input, output).await?;
            return Ok(code);
        }
        Commands::Config {
            command: None,
            flake,
            config,
            state_dir,
            log,
        } => {
            nod::commands::config::execute(flake, config, state_dir, log, output).await?;
        }
        Commands::Secrets { command } => match command {
            SecretCommands::Check { target_args, flake } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                nod::commands::secret::execute_check(
                    ctx,
                    &flake_path,
                    &target_args,
                    verbose,
                    output,
                )
                .await?;
            }
            SecretCommands::Rekey {
                target_args,
                flake,
                dry_run,
                no_backup,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                let options = nod::domain::secret::RekeyOptions {
                    dry_run,
                    backup: !no_backup,
                };
                nod::commands::secret::execute_rekey(
                    ctx,
                    &flake_path,
                    &target_args,
                    options,
                    verbose,
                    output,
                )
                .await?;
            }
        },
        Commands::Store { command } => match command {
            StoreCommands::Optimize { target_args, flake } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                nod::commands::store::execute_optimize(
                    ctx,
                    &flake_path,
                    &target_args,
                    verbose,
                    output,
                )
                .await?;
            }
            StoreCommands::Push {
                target_args,
                flake,
                cache,
                concurrency,
                dry_run,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                let options = nod::domain::cache::CachePushOptions {
                    cache_uri: cache,
                    dry_run,
                    concurrency,
                };
                nod::commands::cache::execute_push(
                    ctx,
                    &flake_path,
                    &target_args,
                    options,
                    verbose,
                    output,
                )
                .await?;
            }
            StoreCommands::Pull {
                root,
                sources,
                closure_digest,
                idempotency_key,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::artifacts::execute_pull(
                    governance,
                    &flake_path,
                    &root,
                    sources,
                    closure_digest,
                    idempotency_key,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            StoreCommands::Serve {
                roots,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::artifacts::execute_serve(
                    governance,
                    &flake_path,
                    roots,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
        },
        Commands::Cache { command } => match command {
            nod::config::options::CacheCommands::Status {
                namespace,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_status(
                    governance,
                    &flake_path,
                    namespace,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Push {
                paths,
                closure,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_cache_push(
                    governance,
                    &flake_path,
                    paths,
                    closure,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Verify {
                store_paths,
                skip_variants,
                namespace,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_verify(
                    governance,
                    &flake_path,
                    store_paths,
                    skip_variants,
                    namespace,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Scrub { args } => {
                let parsed = nod::commands::cache::parse_scrub_cli_args(&args)?;
                let flake_path = effective_flake(Path::new(&parsed.flake), Path::new("."))?;
                nod::commands::cache::execute_scrub(
                    governance,
                    &flake_path,
                    parsed.store_paths,
                    parsed.skip_variants,
                    parsed.namespace,
                    parsed.node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Repair { args } => {
                let parsed = nod::commands::cache::parse_repair_cli_args(&args)?;
                let flake_path = effective_flake(Path::new(&parsed.flake), Path::new("."))?;
                nod::commands::cache::execute_repair(
                    governance,
                    &flake_path,
                    parsed.store_paths,
                    parsed.skip_variants,
                    parsed.dry_run,
                    parsed.namespace,
                    parsed.approval_id,
                    parsed.node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Gc {
                dry_run,
                grace_secs,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_gc(
                    governance,
                    &flake_path,
                    dry_run,
                    grace_secs,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Pin {
                store_path,
                no_closure,
                owner,
                kind,
                ttl_secs,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_pin(
                    governance,
                    &flake_path,
                    store_path,
                    no_closure,
                    owner,
                    kind,
                    ttl_secs,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Unpin {
                ids,
                store_path,
                owner,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_unpin(
                    governance,
                    &flake_path,
                    ids,
                    store_path,
                    owner,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Export {
                destination,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_export(
                    governance,
                    &flake_path,
                    destination,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Delete {
                store_paths,
                namespace_delete,
                reason,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_delete(
                    governance,
                    &flake_path,
                    store_paths,
                    namespace_delete,
                    reason,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::RebuildIndex {
                reset,
                namespace,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_rebuild_index(
                    governance,
                    &flake_path,
                    reset,
                    namespace,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Peers {
                namespace,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::cache::execute_peers(
                    governance,
                    &flake_path,
                    namespace,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Fetch { args } => {
                let parsed = nod::commands::cache::parse_fetch_cli_args(&args)?;
                let flake_path = effective_flake(Path::new(&parsed.flake), Path::new("."))?;
                nod::commands::cache::execute_cache_fetch(
                    governance,
                    &flake_path,
                    parsed.store_path,
                    parsed.deriver,
                    parsed.no_closure,
                    parsed.namespace,
                    parsed.approval_id,
                    parsed.node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Prefetch { args } => {
                let parsed = nod::commands::cache::parse_prefetch_cli_args(&args)?;
                let flake_path = effective_flake(Path::new(&parsed.flake), Path::new("."))?;
                nod::commands::cache::execute_cache_prefetch(
                    governance,
                    &flake_path,
                    parsed.paths,
                    !parsed.no_closure,
                    parsed.target,
                    parsed.namespace,
                    parsed.approval_id,
                    parsed.node_config.as_deref(),
                    output,
                )
                .await?;
            }
            nod::config::options::CacheCommands::Keys { args } => {
                let parsed = nod::commands::cache::parse_keys_cli_args(&args)?;
                let flake_path = effective_flake(Path::new(&parsed.flake), Path::new("."))?;
                nod::commands::cache::execute_keys(governance, &flake_path, &parsed, output)
                    .await?;
            }
            nod::config::options::CacheCommands::Serve {
                artifact_ids,
                hashes,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::artifacts::execute_cache_serve(
                    governance,
                    &flake_path,
                    artifact_ids,
                    hashes,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
        },
        Commands::Authority { command } => match command {
            AuthorityCommands::Keygen {
                key_out,
                public_key_out,
                label,
            } => {
                nod::commands::authority::execute_keygen(&key_out, &public_key_out, label, output)?;
            }
            AuthorityCommands::Sign {
                statement,
                key,
                builder_keys,
                release,
                valid_days,
                expected_offline_days,
                authorization_id,
                out,
                yes,
            } => {
                nod::commands::authority::execute_sign(
                    &statement,
                    &key,
                    &builder_keys,
                    release,
                    valid_days,
                    expected_offline_days,
                    authorization_id,
                    out.as_deref(),
                    yes,
                    output,
                )?;
            }
            AuthorityCommands::StatementSign { draft, key, out } => {
                nod::commands::authority::execute_statement_sign(&draft, &key, &out, output)?;
            }
            AuthorityCommands::Status { flake, node_config } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let loaded_node_config =
                    nod::commands::wiring::load_node_config(node_config.as_deref())?;
                let state_dir = std::env::var_os("NOD_STATE_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| loaded_node_config.state.root.clone());
                let ctx =
                    governance.production_with_node_config(&flake_path, node_config.as_deref())?;
                let ctx = nod::commands::wiring::with_sync(ctx, &state_dir)?;
                nod::commands::authority::execute_status(ctx, output).await?;
            }
            AuthorityCommands::Verify {
                document,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let loaded_node_config =
                    nod::commands::wiring::load_node_config(node_config.as_deref())?;
                let state_dir = std::env::var_os("NOD_STATE_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| loaded_node_config.state.root.clone());
                let ctx =
                    governance.production_with_node_config(&flake_path, node_config.as_deref())?;
                let ctx = nod::commands::wiring::with_sync(ctx, &state_dir)?;
                nod::commands::authority::execute_verify(ctx, &document, output).await?;
            }
        },
        Commands::Graph { format, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let parsed_format = format.parse::<nod::domain::topology::FormatId>()?;
            nod::commands::graph::execute(ctx, &flake_path, parsed_format, verbose).await?;
        }
        Commands::Export { format, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let parsed_format = format.parse::<nod::domain::topology::FormatId>()?;
            nod::commands::export::execute(ctx, &flake_path, parsed_format, verbose).await?;
        }
        Commands::Init {
            dir,
            template,
            name,
        } => {
            let path_buf = dir.map(std::path::PathBuf::from);
            nod::commands::init::execute(path_buf, template, name)?;
        }
        Commands::Iso {
            target,
            flake,
            format,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let options = nod::domain::provision::IsoOptions {
                target_format: format,
            };
            nod::commands::iso::execute(
                ctx,
                &flake_path,
                target.as_deref(),
                options,
                verbose,
                output,
            )
            .await?;
        }
        Commands::Watch {
            target_args,
            flake,
            interval,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path)?;
            let options = nod::domain::watch::WatchOptions {
                poll_interval_secs: interval,
                debounce_ms: 500,
            };
            nod::commands::watch::execute(ctx, &flake_path, &target_args, options, verbose).await?;
        }
        Commands::Sync {
            flake,
            sync,
            once,
            command,
            plan_hash,
            approval_id,
            node_config,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let loaded_node_config =
                nod::commands::wiring::load_node_config(node_config.as_deref())?;
            match command {
                Some(SyncCommand::Status {
                    target_args,
                    drift,
                    offline,
                }) => {
                    let mut options = sync_options(sync, true, &loaded_node_config)?;
                    options.targets.clear();
                    options.all = false;
                    options.tag = None;
                    options.role = None;
                    options.verbose = verbose;
                    let ctx = governance
                        .production_with_node_config(&flake_path, node_config.as_deref())?;
                    let ctx = nod::commands::wiring::with_sync(ctx, &options.state_dir)?;
                    let scope = if target_args.target.is_some()
                        || target_args.tag.is_some()
                        || target_args.role.is_some()
                        || target_args.all
                    {
                        Some(TargetScope {
                            target: target_args.target,
                            tag: target_args.tag,
                            role: target_args.role,
                            all: target_args.all,
                        })
                    } else {
                        None
                    };
                    nod::commands::sync_status::execute(
                        ctx,
                        &flake_path,
                        options,
                        scope,
                        drift,
                        offline,
                        output,
                    )
                    .await?;
                }
                Some(SyncCommand::PullStatus) => {
                    let mut options = sync_options(sync, true, &loaded_node_config)?;
                    options.verbose = verbose;
                    let ctx = governance
                        .production_with_node_config(&flake_path, node_config.as_deref())?;
                    let ctx = nod::commands::wiring::with_sync(ctx, &options.state_dir)?;
                    nod::commands::sync_status::execute_pull_status(ctx, output).await?;
                }
                Some(SyncCommand::Rollback {
                    target_args,
                    dry_run,
                    plan_hash: command_plan_hash,
                    approval_id: command_approval_id,
                }) => {
                    let mut options = sync_options(sync, true, &loaded_node_config)?;
                    let dry_run = dry_run || options.dry_run || options.plan;
                    options.plan = false;
                    if target_args.target.is_some()
                        || target_args.tag.is_some()
                        || target_args.role.is_some()
                        || target_args.all
                    {
                        options.all = target_args.all;
                        options.targets = target_args.target.into_iter().collect();
                        options.tag = target_args.tag;
                        options.role = target_args.role;
                        options.normalize_scope().map_err(ApiError::from)?;
                    }
                    options.verbose = verbose;
                    let (ctx, artifact_runtime) = if dry_run {
                        (
                            governance
                                .production_with_node_config(&flake_path, node_config.as_deref())?,
                            None,
                        )
                    } else {
                        governance
                            .production_with_node_config_and_artifacts(
                                &flake_path,
                                node_config.as_deref(),
                            )
                            .await?
                    };
                    let ctx = nod::commands::wiring::with_sync(ctx, &options.state_dir)?;
                    let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
                    let result = nod::commands::sync::execute_rollback(
                        ctx,
                        &flake_path,
                        options,
                        dry_run,
                        command_plan_hash.or(plan_hash),
                        command_approval_id.or(approval_id),
                        output,
                    )
                    .await;
                    if let Some(runtime) = artifact_runtime {
                        runtime.shutdown().await;
                    }
                    result?;
                }
                None => {
                    let mut options = sync_options(sync, once, &loaded_node_config)?;
                    options.verbose = verbose;
                    let (ctx, artifact_runtime) = if options.dry_run {
                        (
                            governance
                                .production_with_node_config(&flake_path, node_config.as_deref())?,
                            None,
                        )
                    } else {
                        governance
                            .production_with_node_config_and_artifacts(
                                &flake_path,
                                node_config.as_deref(),
                            )
                            .await?
                    };
                    let ctx = nod::commands::wiring::with_sync(ctx, &options.state_dir)?;
                    let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
                    let result = nod::commands::sync::execute(
                        ctx,
                        &flake_path,
                        options,
                        plan_hash,
                        approval_id,
                        output,
                    )
                    .await;
                    if let Some(runtime) = artifact_runtime {
                        runtime.shutdown().await;
                    }
                    result?;
                }
            }
        }
        Commands::Daemon {
            command,
            flake,
            sync,
            reconcile_integrations,
            config,
            node_config,
            socket,
            event_notify,
        } => match command {
            Some(command) => {
                let flake_str = command.flake().unwrap_or(".").to_string();
                let flake_path = effective_flake(Path::new(&flake_str), Path::new("."))?;
                let ctx = governance.production(&flake_path)?;
                nod::commands::daemon::execute_subcommand(ctx, &flake_path, command, output)
                    .await?;
            }
            None => {
                let loaded_node_config =
                    nod::commands::wiring::load_node_config(node_config.as_deref())?;
                let explicit_flake = match flake {
                    Some(path) => Some(effective_flake(Path::new(&path), Path::new("."))?),
                    None => None,
                };
                let default_flake = explicit_flake.clone().unwrap_or_else(PathBuf::new);
                let ctx = governance
                    .production_with_node_config(&default_flake, node_config.as_deref())?;
                let mut options = sync_options(sync, false, &loaded_node_config)?;
                options.verbose = verbose;
                nod::commands::daemon::execute(
                    ctx,
                    explicit_flake,
                    options,
                    reconcile_integrations,
                    config.as_deref(),
                    node_config.as_deref(),
                    &socket,
                    event_notify,
                    governance.policy.clone(),
                    governance.policy_loader.clone(),
                )
                .await?;
            }
        },
    }

    Ok(0)
}

/// Builds the reconciler options by overlaying CLI overrides on node-config
/// `[gitops]` defaults and compiled defaults.
fn sync_options(
    args: SyncArgs,
    once: bool,
    node_config: &NodeConfig,
) -> Result<SyncOptions, ApiError> {
    let mut options = SyncOptions::default();
    if let Some(gitops) = &node_config.gitops {
        options.apply_gitops_defaults(gitops);
    }
    let cli_scope =
        args.all || !args.targets.is_empty() || args.tag.is_some() || args.role.is_some();
    if cli_scope {
        options.clear_scope();
        options.targets = args.targets.clone();
        options.all = args.all;
        options.tag = args.tag.clone();
        options.role = args.role.clone();
    }
    options.normalize_scope().map_err(ApiError::from)?;

    if let Some(remote) = args.remote {
        options.remote = remote;
    }
    if let Some(branch) = args.branch {
        options.branch = branch;
    }
    if let Some(interval) = args.interval {
        options.interval_secs = interval;
    }
    if let Some(gate) = args.gate_interval {
        options.gate_interval_secs = gate;
    }
    if let Some(backoff) = args.offline_backoff {
        options.offline_backoff_secs = backoff;
    }
    if let Some(backoff_max) = args.offline_backoff_max {
        options.offline_backoff_max_secs = backoff_max;
    }
    if let Some(gone_after) = args.gone_after {
        options.gone_after_secs = gone_after;
    }
    if let Some(jitter) = args.jitter {
        options.jitter_percent = jitter;
    }
    if let Some(state_dir) = args.state_dir {
        options.state_dir = state_dir;
    } else {
        options.state_dir = node_config.state.root.clone();
    }
    if let Some(strategy) = &args.strategy {
        let parsed = nod::domain::plan::RolloutStrategy::parse(strategy).ok_or_else(|| {
            ApiError::invalid_input(format!(
                "unknown rollout strategy '{}' (expected all, canary or batch)",
                strategy
            ))
        })?;
        options.strategy = parsed;
    }
    if let Some(batch_size) = args.batch_size {
        options.batch_size = batch_size;
    }
    if let Some(concurrency) = args.concurrency {
        options.concurrency = concurrency;
    }
    if let Some(builder) = args.builder {
        options.builder = Some(builder);
    }
    if let Some(fail_fast) = args.fail_fast {
        options.fail_fast = fail_fast;
    }
    if let Some(no_auto_rollback) = args.no_auto_rollback {
        if no_auto_rollback {
            options.auto_rollback = false;
        }
    }
    if let Some(canary_hold_secs) = args.canary_hold_secs {
        options.canary_hold_secs = canary_hold_secs;
    }
    if let Some(require_canary_healthy) = args.require_canary_healthy {
        options.require_canary_healthy = require_canary_healthy;
    }
    if let Some(allow_downgrade) = args.allow_downgrade {
        options.allow_downgrade = allow_downgrade;
    }
    if let Some(require_signature) = args.require_signature {
        options.require_signature = require_signature;
    }
    if !args.last_hosts.is_empty() {
        options.last_hosts = args.last_hosts;
    }
    options.notify = args.notify;
    options.json = false;
    options.verbose = false;
    options.dry_run = args.dry_run || args.plan;
    options.plan = args.plan;
    options.once = once;
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_options_maps_canary_gate_flags() {
        let cli = Cli::try_parse_from([
            "nod",
            "sync",
            "--canary-hold-secs",
            "12",
            "--require-canary-healthy",
            "--once",
        ])
        .expect("sync flags parse");
        let Commands::Sync { sync, .. } = cli.command else {
            panic!("expected sync");
        };
        let options = sync_options(sync, true, &NodeConfig::default()).unwrap();
        assert_eq!(options.canary_hold_secs, 12);
        assert!(options.require_canary_healthy);
        assert!(options.once);
    }
    #[test]
    fn sync_options_merges_node_gitops_defaults_and_cli_overrides() {
        use nod::domain::node_config::NodeConfig;
        let node = NodeConfig::parse(
            r#"
[state]
root = "/srv/nod-state"
[capabilities]
enabled = ["desired.gitops"]
[gitops]
remote = "upstream"
branch = "prod"
interval_secs = 30
gate_interval_secs = 10
targets = ["web-01"]
concurrency = 6
auto_rollback = true
[gitops.build]
pool = ["tag:builder", "local"]
max_parallel = 2
"#,
        )
        .unwrap();
        let cli = Cli::try_parse_from([
            "nod",
            "sync",
            "--branch",
            "override",
            "--tag",
            "prod",
            "--no-auto-rollback",
            "--builder",
            "buildy",
            "--once",
        ])
        .expect("sync flags parse");
        let Commands::Sync { sync, .. } = cli.command else {
            panic!("expected sync");
        };
        let options = sync_options(sync, true, &node).unwrap();
        assert_eq!(options.remote, "upstream");
        assert_eq!(options.branch, "override");
        assert_eq!(options.interval_secs, 30);
        assert_eq!(options.gate_interval_secs, 10);
        assert_eq!(options.concurrency, 6);
        assert_eq!(options.state_dir, PathBuf::from("/srv/nod-state"));
        assert_eq!(
            options.build_pool,
            vec!["tag:builder".to_string(), "local".to_string()]
        );
        assert_eq!(options.build_max_parallel, 2);
        assert_eq!(options.builder.as_deref(), Some("buildy"));
        assert!(!options.auto_rollback);
        // A CLI scope selector replaces the node-config scope.
        assert!(options.targets.is_empty());
        assert!(!options.all);
        assert_eq!(options.tag.as_deref(), Some("prod"));
        assert!(options.once);
    }

    #[test]
    fn daemon_flake_is_optional_for_runtime_only_startup() {
        let cli = Cli::try_parse_from(["nod", "daemon", "--node-config", "/etc/nod/node.toml"])
            .expect("daemon parses without flake");
        let Commands::Daemon { flake, .. } = cli.command else {
            panic!("expected daemon");
        };
        assert!(flake.is_none());
    }
}
