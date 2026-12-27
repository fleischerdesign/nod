//! `nod store pull|serve` and `nod cache serve` operator commands.

use std::path::Path;
use std::sync::Arc;

use colored::Colorize;

use crate::application::contract::ApiError;
use crate::application::operations::store::StoreServeOutput;
use crate::application::operations::store::{
    cache_serve, store_pull, store_serve, CacheServeInput, StorePathSource, StorePullInput,
    StoreServeInput,
};
use crate::application::operations::OperationsContext;
use crate::application::store_path::StoreDistributionService;
use crate::commands::output::OutputOptions;
use crate::commands::wiring;
use crate::domain::control::ResolvedDaemonTarget;
use crate::domain::node_config::NodeConfig;
use crate::domain::ports::transport::TransportPort;
use crate::infrastructure::artifacts::RuntimeArtifacts;
use crate::infrastructure::control::{local_daemon_socket, DaemonClient};
use crate::infrastructure::transport::IrohTransport;

struct ArtifactRuntimeGuard {
    runtime: RuntimeArtifacts,
    iroh: Option<Arc<IrohTransport>>,
}

impl ArtifactRuntimeGuard {
    async fn shutdown(self) {
        if let Some(iroh) = &self.iroh {
            let _ = iroh.close().await;
        }
        self.runtime.shutdown().await;
    }
}

fn load_node_config(path: Option<&Path>) -> Result<NodeConfig, ApiError> {
    match path {
        Some(path) => {
            crate::infrastructure::config::node_config::load(path).map_err(ApiError::from)
        }
        None => Ok(NodeConfig::default()),
    }
}

async fn start_artifact_runtime(
    config: &NodeConfig,
    require_iroh: bool,
) -> Result<ArtifactRuntimeGuard, ApiError> {
    if !config.artifacts.enabled {
        return Err(ApiError::config(
            "artifact service is disabled; set [artifacts] enabled = true in the node config",
        ));
    }
    let keypair = crate::infrastructure::identity_store::load_or_generate_node_identity(config)?;
    let use_iroh = require_iroh || config.transport.iroh.enabled;
    if use_iroh {
        if !config.transport.iroh.enabled {
            return Err(ApiError::config(
                "Iroh artifact transfer requires [transport.iroh] enabled = true",
            ));
        }
        let keypair = keypair.ok_or_else(|| {
            ApiError::config(
                "Iroh artifact transfer requires a node identity key (configure identity.key_path)",
            )
        })?;
        let (runtime, iroh) = RuntimeArtifacts::start_standalone_iroh(config, &keypair).await?;
        Ok(ArtifactRuntimeGuard {
            runtime,
            iroh: Some(iroh),
        })
    } else {
        let runtime = RuntimeArtifacts::start(config, keypair.as_ref(), None).await?;
        Ok(ArtifactRuntimeGuard {
            runtime,
            iroh: None,
        })
    }
}

fn build_store_operations_context(
    governance: &wiring::Governance,
    flake_path: &Path,
    service: Arc<StoreDistributionService>,
    output: &OutputOptions,
    node_config_path: Option<&Path>,
    node_config: &NodeConfig,
) -> Result<OperationsContext, ApiError> {
    // Bind the configured state.root explicitly so `--node-config` drives
    // approvals/audit/state lookup instead of relying on the ambient default
    // `/var/lib/nod`.
    let bound = governance.with_state_dir(node_config.state.root.clone());
    let app = bound.production_with_node_config(flake_path, node_config_path)?;
    let app = app.with_store_path_service(service);
    let app = wiring::with_stream_sink(app, output);
    Ok(OperationsContext::new(Arc::new(app), flake_path)
        .with_verbose(output.verbose)
        .with_state_dir(node_config.state.root.clone()))
}

fn build_artifact_operations_context(
    governance: &wiring::Governance,
    flake_path: &Path,
    runtime: &RuntimeArtifacts,
    output: &OutputOptions,
    node_config_path: Option<&Path>,
    node_config: &NodeConfig,
) -> Result<OperationsContext, ApiError> {
    let bound = governance.with_state_dir(node_config.state.root.clone());
    let app = bound.production_with_node_config(flake_path, node_config_path)?;
    let app = app.with_artifact_service(runtime.service());
    let app = wiring::with_stream_sink(app, output);
    Ok(OperationsContext::new(Arc::new(app), flake_path)
        .with_verbose(output.verbose)
        .with_state_dir(node_config.state.root.clone()))
}

fn parse_source_arg(raw: &str) -> Result<StorePathSource, ApiError> {
    let (node_id, ticket) = raw.split_once('=').ok_or_else(|| {
        ApiError::invalid_input_code(
            "store.invalid",
            "--source must use `<node-id>=<ticket>` syntax",
        )
    })?;
    if node_id.is_empty() || ticket.is_empty() {
        return Err(ApiError::invalid_input_code(
            "store.invalid",
            "--source must use `<node-id>=<ticket>` syntax",
        ));
    }
    Ok(StorePathSource {
        node_id: node_id.to_string(),
        ticket: ticket.to_string(),
    })
}

/// Executes `nod store pull`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_pull(
    governance: &wiring::Governance,
    flake_path: &Path,
    root: &str,
    sources: Vec<String>,
    closure_digest: Option<String>,
    idempotency_key: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let config = load_node_config(node_config_path)?;
    let sources = sources
        .iter()
        .map(|source| parse_source_arg(source))
        .collect::<Result<Vec<_>, _>>()?;
    let runtime = wiring::start_store_path_runtime(&config, true).await?;
    let cancellation = crate::domain::store_path::StorePathCancellation::new();
    let signal_cancellation = cancellation.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_cancellation.cancel();
        }
    });
    let ctx = build_store_operations_context(
        governance,
        flake_path,
        runtime.service(),
        output,
        node_config_path,
        &config,
    )?
    .with_store_path_cancellation(cancellation);
    let result = store_pull(
        &ctx,
        StorePullInput {
            sources,
            root: root.to_string(),
            closure_digest,
            idempotency_key,
            approval_id,
        },
    )
    .await;
    signal_task.abort();
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::CapabilityId::StorePull.as_str(),
            &report,
        )?;
    } else {
        println!(
            "{} {} ({})",
            "pulled".green().bold(),
            report.root.bold(),
            report.closure_digest
        );
        if let Some(source) = &report.source_node_id {
            println!("  source node: {source}");
        }
        if let Some(gc_root) = &report.gc_root {
            println!("  gc root: {gc_root}");
        }
        println!(
            "  paths: {} total, {} imported, {} already present ({} missing bytes, {} bytes downloaded)",
            report.paths_total,
            report.paths_imported,
            report.paths_already_present,
            report.bytes_missing,
            report.bytes_downloaded
        );
        println!(
            "  chunks: {} downloaded, {} reused",
            report.chunks_downloaded, report.chunks_reused
        );
        if report.idempotent_replay {
            println!("  idempotent replay of a recorded result");
        }
    }
    Ok(())
}

/// Executes `nod store serve`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_serve(
    governance: &wiring::Governance,
    flake_path: &Path,
    roots: Vec<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let config = load_node_config(node_config_path)?;
    let roots = if roots.is_empty() {
        config.store.serve.serve_paths.clone()
    } else {
        roots
    };
    let daemon_target = ResolvedDaemonTarget::Local {
        socket: local_daemon_socket(),
    };
    let daemon = DaemonClient::from_env();
    let served = if daemon.ping(&daemon_target).await.is_ok() {
        // A running daemon owns the live Iroh endpoint and published state;
        // register the closure there instead of creating a competing
        // one-shot serving process.
        let value = daemon
            .execute_capability(
                &daemon_target,
                "store.serve",
                serde_json::json!({
                    "roots": roots,
                    "approval_id": approval_id,
                }),
            )
            .await
            .map_err(ApiError::from)?;
        serde_json::from_value::<StoreServeOutput>(value).map_err(|error| {
            ApiError::internal(format!(
                "daemon store.serve returned invalid output: {error}"
            ))
        })?
    } else {
        let runtime = wiring::start_store_path_runtime(&config, false).await?;
        let ctx = build_store_operations_context(
            governance,
            flake_path,
            runtime.service(),
            output,
            node_config_path,
            &config,
        )?;
        let result = store_serve(&ctx, StoreServeInput { roots, approval_id }).await;
        runtime.shutdown().await;
        result?
    };
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::CapabilityId::StoreServe.as_str(),
            &served,
        )?;
    } else {
        for root in &served.roots {
            println!(
                "{} {} closure={} paths={} bytes={} signer={}",
                "serving".green().bold(),
                root.root.bold(),
                root.closure_digest,
                root.path_count,
                root.total_nar_bytes,
                root.signer_node_id
            );
        }
        if let Some(ticket) = &served.source_ticket {
            println!("  source ticket: {ticket}");
        }
    }
    Ok(())
}

/// Executes `nod cache serve`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_cache_serve(
    governance: &wiring::Governance,
    flake_path: &Path,
    artifact_ids: Vec<String>,
    hashes: Vec<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let config = load_node_config(node_config_path)?;
    let guard = start_artifact_runtime(&config, false).await?;
    let ctx = build_artifact_operations_context(
        governance,
        flake_path,
        &guard.runtime,
        output,
        node_config_path,
        &config,
    )?;
    let result = cache_serve(
        &ctx,
        CacheServeInput {
            artifact_ids,
            hashes,
            approval_id,
        },
    )
    .await;
    guard.shutdown().await;
    let served = result?;
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::CapabilityId::CacheServe.as_str(),
            &served,
        )?;
    } else {
        for artifact in &served.artifacts {
            println!(
                "{} artifact {} manifest={}",
                "serving".green().bold(),
                artifact.artifact_id.bold(),
                artifact.manifest_hash
            );
        }
        for hash in &served.served_hashes {
            println!("{} blob {}", "serving".green().bold(), hash);
        }
        if let Some(ticket) = &served.source_ticket {
            println!("  source ticket: {ticket}");
        }
    }
    Ok(())
}
