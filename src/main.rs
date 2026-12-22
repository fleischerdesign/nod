use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use nod::application::catalog::{spec as catalog_spec, CapabilityId};
use nod::application::contract::ApiError;
use nod::application::operations::TargetScope;
use nod::commands::output::{resolve_color, OutputOptions};
use nod::commands::wiring::Governance;
use nod::config::options::{
    AgentCommands, Cli, Commands, DaemonCommands, LogFormat, ProviderCommands, SecretCommands,
    StoreCommands, SyncArgs, SyncCommand, TargetArgs,
};
use nod::domain::config::CliOverrides;
use nod::domain::watch::SyncOptions;
use nod::infrastructure::config::toml_config::effective_flake;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let operation = operation_id(&cli.command);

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
    let outcome = if result.is_ok() {
        "completed"
    } else {
        "failed"
    };
    let audit_result =
        nod::commands::cli_policy::audit_cli_command(&governance, cli_policy, outcome).await;
    match (result, audit_result) {
        (Ok(()), Ok(())) => std::process::ExitCode::SUCCESS,
        (Ok(()), Err(error)) => {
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
        Commands::Build { .. }
        | Commands::Check { .. }
        | Commands::Ssh { .. }
        | Commands::Dashboard { .. }
        | Commands::Repl { .. }
        | Commands::Reboot { .. }
        | Commands::Graph { .. }
        | Commands::Export { .. }
        | Commands::Init { .. }
        | Commands::Watch { .. }
        | Commands::Mcp { .. } => false,
        Commands::Daemon { command, .. } => matches!(
            command,
            Some(command) if !matches!(command, DaemonCommands::Bridge { .. })
        ),
        Commands::Provider { command } => matches!(
            command,
            ProviderCommands::Status { .. } | ProviderCommands::Adopt { .. }
        ),
        _ => true,
    }
}

fn operation_id(command: &Commands) -> &'static str {
    match command {
        Commands::Capabilities => CapabilityId::CapabilitiesList.as_str(),
        Commands::Approve { .. } => "approve",
        Commands::Approvals { .. } => "approvals",
        Commands::Agent { command } => match command {
            AgentCommands::Add { .. } => "agent_add",
            AgentCommands::List { .. } => "agent_list",
            AgentCommands::Revoke { .. } => "agent_revoke",
            AgentCommands::Rotate { .. } => "agent_rotate",
        },
        Commands::Mcp { .. } => "mcp",
        Commands::Switch { .. } | Commands::Test { .. } | Commands::Boot { .. } => {
            CapabilityId::DeployApply.as_str()
        }
        Commands::Status { .. } => CapabilityId::FleetStatus.as_str(),
        Commands::Diff { .. } => CapabilityId::FleetDiff.as_str(),
        Commands::Plan { .. } => CapabilityId::FleetPlan.as_str(),
        Commands::Drift { .. } => CapabilityId::FleetDrift.as_str(),
        Commands::Rollback { .. } => CapabilityId::RollbackApply.as_str(),
        Commands::Audit { verify: true, .. } => "audit_verify",
        Commands::Audit { verify: false, .. } => CapabilityId::AuditList.as_str(),
        Commands::Sync { sync, command, .. } => match command {
            Some(SyncCommand::Status { .. }) => CapabilityId::SyncStatus.as_str(),
            None => {
                if sync.dry_run || sync.plan {
                    CapabilityId::SyncPlan.as_str()
                } else {
                    CapabilityId::SyncApply.as_str()
                }
            }
        },
        Commands::Provider { command } => match command {
            ProviderCommands::Status { .. } => CapabilityId::ProviderStatus.as_str(),
            ProviderCommands::Adopt { .. } => "provider_adopt",
            ProviderCommands::List { .. } => "provider_list",
            ProviderCommands::Inspect { .. } => "provider_inspect",
            ProviderCommands::Schema { .. } => "provider_schema",
            ProviderCommands::Test { .. } => "provider_test",
        },
        Commands::Reconcile {
            apply, rollback, ..
        } => {
            if *rollback {
                CapabilityId::ProviderRollback.as_str()
            } else if *apply {
                CapabilityId::ProviderApply.as_str()
            } else {
                CapabilityId::ProviderPlan.as_str()
            }
        }
        Commands::Exec { .. } => "exec",
        Commands::Build { .. } => "build",
        Commands::Check { .. } => "check",
        Commands::Ssh { .. } => "ssh",
        Commands::Dashboard { .. } => "dashboard",
        Commands::Inputs { .. } => "inputs",
        Commands::Metadata { .. } => "metadata",
        Commands::Update { .. } => "update",
        Commands::Generations { .. } => "generations",
        Commands::Gc { .. } => "gc",
        Commands::Copy { .. } => "copy",
        Commands::Eval { .. } => "eval",
        Commands::Repl { .. } => "repl",
        Commands::Info { .. } => "info",
        Commands::Reboot { .. } => "reboot",
        Commands::Config { .. } => "config",
        Commands::Secrets { command } => match command {
            SecretCommands::Check { .. } => "secrets_check",
            SecretCommands::Rekey { .. } => "secrets_rekey",
        },
        Commands::Store { command } => match command {
            StoreCommands::Optimize { .. } => "store_optimize",
            StoreCommands::Pull { .. } => CapabilityId::StorePull.as_str(),
            StoreCommands::Serve { .. } => CapabilityId::StoreServe.as_str(),
        },
        Commands::Cache { command } => match command {
            nod::config::options::CacheCommands::Push { .. } => "cache_push",
            nod::config::options::CacheCommands::Serve { .. } => CapabilityId::CacheServe.as_str(),
        },
        Commands::Graph { .. } => "graph",
        Commands::Export { .. } => "export",
        Commands::Bootstrap { .. } => "bootstrap",
        Commands::Init { .. } => "init",
        Commands::Iso { .. } => "iso",
        Commands::Watch { .. } => "watch",
        Commands::Daemon { command, .. } => match command {
            None => "daemon",
            Some(DaemonCommands::Bridge { .. }) => "daemon",
            Some(DaemonCommands::Status { all: true, .. }) => {
                CapabilityId::DaemonFleetStatus.as_str()
            }
            Some(DaemonCommands::Status { .. }) => CapabilityId::DaemonStatus.as_str(),
            Some(DaemonCommands::Metrics { .. }) => CapabilityId::DaemonMetrics.as_str(),
            Some(DaemonCommands::Ownership { .. }) => CapabilityId::DaemonOwnership.as_str(),
            Some(DaemonCommands::Events { .. }) => CapabilityId::DaemonEvents.as_str(),
            Some(DaemonCommands::Trigger { .. }) => CapabilityId::DaemonTrigger.as_str(),
            Some(DaemonCommands::Pause { .. }) => CapabilityId::DaemonPause.as_str(),
            Some(DaemonCommands::Resume { .. }) => CapabilityId::DaemonResume.as_str(),
            Some(DaemonCommands::Reload { .. }) => CapabilityId::DaemonReload.as_str(),
            Some(DaemonCommands::Drain { .. }) => CapabilityId::DaemonDrain.as_str(),
        },
    }
}

async fn run(
    cli: Cli,
    output: &OutputOptions,
    governance: &Governance,
    mcp_flake: Option<PathBuf>,
) -> Result<(), ApiError> {
    let verbose = output.verbose;
    let quiet = output.quiet;
    match cli.command {
        Commands::Capabilities => {
            let ctx = governance.operations(Path::new("."));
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
            ttl,
            request,
            socket,
            state_dir,
        } => {
            nod::commands::approve::execute_approve(
                governance.policy.clone(),
                capability,
                plan_hash,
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
            ssh_args,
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
            let overrides = ssh_args.into();
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, overrides)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::switch::execute(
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
            .await?;
        }
        Commands::Test {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            ssh_args,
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
            let overrides = ssh_args.into();
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production(&flake_path, overrides)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::test::execute(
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
            .await?;
        }
        Commands::Boot {
            target_args:
                TargetArgs {
                    target,
                    tag,
                    role,
                    all,
                },
            ssh_args,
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
            let overrides = ssh_args.into();
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production(&flake_path, overrides)?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::boot::execute(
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
            .await?;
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
        } => {
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::build::execute(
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
            .await?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            ssh_args,
            flake,
        } => {
            let overrides = ssh_args.into();
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, overrides)?;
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
            ssh_args,
            flake,
        } => {
            let overrides = ssh_args.into();
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, overrides)?;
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
            user,
            port,
            approval_id,
        } => {
            let overrides = CliOverrides {
                user,
                port,
                identity_file: None,
            };
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, overrides)?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
                nod::commands::audit::execute(ctx, &flake_path, target.as_deref(), limit, output)
                    .await?;
            }
        }
        Commands::Ssh {
            flake,
            target,
            tag,
            role,
            sudo,
            command,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::ssh::execute(
                ctx,
                Some(&flake_path),
                target.as_deref(),
                tag.as_deref(),
                role.as_deref(),
                sudo,
                &command,
            )
            .await?;
        }
        Commands::Exec {
            target,
            flake,
            tag,
            role,
            all,
            sudo,
            concurrency,
            fail_fast,
            command,
        } => {
            let flake_path = effective_flake(
                flake.as_deref().unwrap_or_else(|| Path::new(".")),
                Path::new("."),
            )?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::exec::execute(
                ctx,
                Some(&flake_path),
                target.as_deref(),
                tag.as_deref(),
                role.as_deref(),
                all,
                sudo,
                concurrency,
                fail_fast,
                output,
                &command,
            )
            .await?;
        }
        Commands::Dashboard { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::dashboard::execute(Arc::new(ctx), &flake_path).await?;
        }
        Commands::Inputs { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::inputs::execute(ctx, &flake_path, output).await?;
        }
        Commands::Metadata { flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::metadata::execute(ctx, &flake_path, output).await?;
        }
        Commands::Update { flake, inputs } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::update::execute(ctx, &flake_path, inputs, output).await?;
        }
        Commands::Generations { target_args, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
        Commands::Repl { target, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            nod::commands::repl::execute(ctx, &flake_path, target.as_deref(), verbose).await?;
        }
        Commands::Info { target_args, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            ProviderCommands::Adopt {
                provider,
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
                nod::commands::adopt::execute(
                    provider.as_deref(),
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
            ProviderCommands::Status {
                provider,
                state_dir,
                flake,
                config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
                nod::commands::provider_status::execute(
                    ctx,
                    &flake_path,
                    provider.as_deref(),
                    &state_dir,
                    config.as_deref(),
                    output,
                )
                .await?
            }
        },
        Commands::Config {
            flake,
            config,
            state_dir,
            log,
        } => {
            nod::commands::config::execute(flake, config, state_dir, log, output).await?;
        }
        Commands::Reconcile {
            provider,
            command,
            settings,
            desired,
            apply,
            rollback,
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
            nod::commands::reconcile::execute(
                ctx,
                &flake_path,
                provider.as_deref(),
                command.as_deref(),
                settings.as_deref(),
                desired.as_deref(),
                apply,
                rollback,
                plan_hash.as_deref(),
                approval_id.as_deref(),
                &state_dir,
                config.as_deref(),
                &protect,
                max_deletions,
                &env,
                output,
            )
            .await?;
        }
        Commands::Secrets { command } => match command {
            SecretCommands::Check { target_args, flake } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
                nod::commands::store::execute_optimize(
                    ctx,
                    &flake_path,
                    &target_args,
                    verbose,
                    output,
                )
                .await?;
            }
            StoreCommands::Pull {
                source,
                transport,
                manifest_file,
                manifest_hash,
                idempotency_key,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::artifacts::execute_pull(
                    governance,
                    &flake_path,
                    &source,
                    transport.as_deref(),
                    manifest_file.as_deref(),
                    manifest_hash,
                    idempotency_key,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
            StoreCommands::Serve {
                paths,
                artifact_id,
                approval_id,
                flake,
                node_config,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                nod::commands::artifacts::execute_serve(
                    governance,
                    &flake_path,
                    paths,
                    artifact_id,
                    approval_id,
                    node_config.as_deref(),
                    output,
                )
                .await?;
            }
        },
        Commands::Cache { command } => match command {
            nod::config::options::CacheCommands::Push {
                target_args,
                flake,
                cache,
                concurrency,
                dry_run,
            } => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
        Commands::Graph { format, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            let parsed_format = format
                .parse::<nod::domain::topology::GraphFormat>()
                .map_err(nod::domain::errors::NodError::config)?;
            nod::commands::graph::execute(ctx, &flake_path, parsed_format, verbose).await?;
        }
        Commands::Export { format, flake } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            let parsed_format = format
                .parse::<nod::domain::topology::ExportFormat>()
                .map_err(nod::domain::errors::NodError::config)?;
            nod::commands::export::execute(ctx, &flake_path, parsed_format, verbose).await?;
        }
        Commands::Bootstrap {
            target,
            ip,
            user,
            port,
            flake,
            no_disko,
            no_kexec,
            debug,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
            let options = nod::domain::provision::BootstrapOptions {
                target_ip: ip,
                ssh_user: user,
                ssh_port: port,
                disko: !no_disko,
                no_kexec,
                debug,
            };
            nod::commands::bootstrap::execute(ctx, &flake_path, &target, options, verbose, output)
                .await?;
        }
        Commands::Init {
            dir,
            template,
            name,
        } => {
            let parsed_template = template
                .parse::<nod::domain::provision::InitTemplate>()
                .map_err(nod::domain::errors::NodError::config)?;
            let path_buf = dir.map(std::path::PathBuf::from);
            nod::commands::init::execute(path_buf, parsed_template, name)?;
        }
        Commands::Iso {
            target,
            flake,
            format,
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
            let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
        } => {
            let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
            match command {
                Some(SyncCommand::Status {
                    target_args,
                    drift,
                    offline,
                }) => {
                    let mut options = SyncOptions {
                        remote: sync.remote.clone(),
                        branch: sync.branch.clone(),
                        state_dir: sync.state_dir.clone(),
                        verbose,
                        ..Default::default()
                    };
                    options.targets.clear();
                    options.all = false;
                    options.tag = None;
                    options.role = None;
                    let ctx = governance.production(&flake_path, CliOverrides::default())?;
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
                None => {
                    let mut options = sync_options(sync, once);
                    options.verbose = verbose;
                    let ctx = governance.production(&flake_path, CliOverrides::default())?;
                    let ctx = nod::commands::wiring::with_sync(ctx, &options.state_dir)?;
                    let ctx = nod::commands::wiring::with_stream_sink(ctx, output);
                    nod::commands::sync::execute(
                        ctx,
                        &flake_path,
                        options,
                        plan_hash,
                        approval_id,
                        output,
                    )
                    .await?;
                }
            }
        }
        Commands::Daemon {
            command,
            flake,
            sync,
            reconcile_providers,
            config,
            node_config,
            socket,
            event_notify,
        } => match command {
            Some(DaemonCommands::Bridge { socket }) => {
                nod::commands::daemon::bridge(&socket).await?;
            }
            Some(command) => {
                let flake_str = command.flake().unwrap_or(".").to_string();
                let flake_path = effective_flake(Path::new(&flake_str), Path::new("."))?;
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
                nod::commands::daemon::execute_subcommand(ctx, &flake_path, command, output)
                    .await?;
            }
            None => {
                let flake_path = effective_flake(Path::new(&flake), Path::new("."))?;
                let ctx = governance.production(&flake_path, CliOverrides::default())?;
                let mut options = sync_options(sync, false);
                options.verbose = verbose;
                nod::commands::daemon::execute(
                    ctx,
                    &flake_path,
                    options,
                    reconcile_providers,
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

    Ok(())
}

/// Builds the reconciler options from the CLI surface.
fn sync_options(args: SyncArgs, once: bool) -> SyncOptions {
    SyncOptions {
        remote: args.remote,
        branch: args.branch,
        interval_secs: args.interval,
        gate_interval_secs: args.gate_interval,
        offline_backoff_secs: args.offline_backoff,
        offline_backoff_max_secs: args.offline_backoff_max,
        gone_after_secs: args.gone_after,
        jitter_percent: args.jitter,
        targets: args.targets,
        all: args.all,
        tag: args.tag,
        role: args.role,
        state_dir: args.state_dir,
        strategy: args.strategy,
        batch_size: args.batch_size,
        concurrency: args.concurrency,
        fail_fast: args.fail_fast,
        auto_rollback: !args.no_auto_rollback,
        canary_hold_secs: args.canary_hold_secs,
        require_canary_healthy: args.require_canary_healthy,
        allow_downgrade: args.allow_downgrade,
        require_signature: args.require_signature,
        last_hosts: args.last_hosts,
        notify: args.notify,
        json: false,
        verbose: false,
        dry_run: args.dry_run || args.plan,
        plan: args.plan,
        once,
    }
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
        let options = sync_options(sync, true);
        assert_eq!(options.canary_hold_secs, 12);
        assert!(options.require_canary_healthy);
        assert!(options.once);
    }
}
