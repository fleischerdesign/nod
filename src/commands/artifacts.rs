//! `nod store pull|serve` and `nod cache serve` operator commands.

use std::path::Path;
use std::sync::Arc;

use colored::Colorize;

use crate::application::contract::ApiError;
use crate::application::operations::store::{
    cache_serve, store_pull, store_serve, CacheServeInput, StorePullInput, StoreServeInput,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::commands::wiring;
use crate::domain::artifact::ArtifactManifest;
use crate::domain::errors::NodError;
use crate::domain::node_config::NodeConfig;
use crate::domain::ports::transport::TransportPort;
use crate::infrastructure::artifacts::RuntimeArtifacts;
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

async fn start_runtime(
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

fn build_operations_context(
    governance: &wiring::Governance,
    flake_path: &Path,
    runtime: &RuntimeArtifacts,
    output: &OutputOptions,
    node_config_path: Option<&Path>,
    node_config: &NodeConfig,
) -> Result<OperationsContext, ApiError> {
    // Bind the configured state.root explicitly so `--node-config` drives
    // approvals/audit/state lookup instead of relying on the ambient default
    // `/var/lib/nod`.
    let bound = governance.with_state_dir(node_config.state.root.clone());
    let app = bound.production_with_node_config(flake_path, node_config_path)?;
    let app = app.with_artifact_service(runtime.service());
    let app = wiring::with_stream_sink(app, output);
    Ok(OperationsContext::new(Arc::new(app), flake_path)
        .with_verbose(output.verbose)
        .with_state_dir(node_config.state.root.clone()))
}

/// Executes `nod store pull`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_pull(
    governance: &wiring::Governance,
    flake_path: &Path,
    source: &str,
    transport: Option<&str>,
    manifest_file: Option<&Path>,
    manifest_hash: Option<String>,
    idempotency_key: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let config = load_node_config(node_config_path)?;
    let manifest = match manifest_file {
        Some(path) => {
            let raw = std::fs::read_to_string(path).map_err(|error| {
                NodError::config(format!(
                    "cannot read artifact manifest {}: {error}",
                    path.display()
                ))
            })?;
            let manifest: ArtifactManifest = serde_json::from_str(&raw).map_err(|error| {
                NodError::config(format!(
                    "invalid artifact manifest {}: {error}",
                    path.display()
                ))
            })?;
            Some(manifest)
        }
        None => None,
    };
    let source_transport = crate::domain::artifact::ArtifactSource::resolve(source, transport)?;
    let require_iroh = source_transport.transport == "iroh";
    let guard = start_runtime(&config, require_iroh).await?;
    let ctx = build_operations_context(
        governance,
        flake_path,
        &guard.runtime,
        output,
        node_config_path,
        &config,
    )?;
    let result = store_pull(
        &ctx,
        StorePullInput {
            source: source.to_string(),
            transport: transport.map(ToOwned::to_owned),
            manifest,
            manifest_hash,
            idempotency_key,
            approval_id,
        },
    )
    .await;
    guard.shutdown().await;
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
            report.artifact_id.bold(),
            report.content_hash
        );
        if let Some(root) = &report.nix_store_path {
            println!("  store path: {root}");
        }
        if let Some(gc_root) = &report.gc_root {
            println!("  gc root: {gc_root}");
        }
        println!(
            "  chunks: {} downloaded, {} deduplicated ({} bytes)",
            report.chunks_downloaded, report.chunks_deduplicated, report.bytes_downloaded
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
    paths: Vec<String>,
    artifact_id: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let config = load_node_config(node_config_path)?;
    let paths = if paths.is_empty() {
        config.artifacts.serve_store_paths.clone()
    } else {
        paths
    };
    let guard = start_runtime(&config, false).await?;
    let ctx = build_operations_context(
        governance,
        flake_path,
        &guard.runtime,
        output,
        node_config_path,
        &config,
    )?;
    let result = store_serve(
        &ctx,
        StoreServeInput {
            paths,
            artifact_id,
            approval_id,
        },
    )
    .await;
    guard.shutdown().await;
    let served = result?;
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::CapabilityId::StoreServe.as_str(),
            &served,
        )?;
    } else {
        for artifact in &served.artifacts {
            println!(
                "{} {} manifest={} root={}",
                "serving".green().bold(),
                artifact.artifact_id.bold(),
                artifact.manifest_hash,
                artifact.nix_store_path.as_deref().unwrap_or("-")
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
    let guard = start_runtime(&config, false).await?;
    let ctx = build_operations_context(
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
