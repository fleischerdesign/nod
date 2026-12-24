//! `nod store push` and `nod cache …` commands: host closure push to remote
//! binary caches (ADR-019) and the local namespace cache engine operations.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::selection::{DefaultScope, TargetAxes, TargetRequirement, TargetSelection};
use crate::application::use_cases::push_cache::PushCacheUseCase;
use crate::commands::output::OutputOptions;
use crate::commands::targets;
use crate::config::options::TargetArgs;
use crate::domain::cache::CachePushOptions;
use crate::domain::errors::NodError;

pub async fn execute_push(
    ctx: AppContext,
    flake_path: &Path,
    target_args: &TargetArgs,
    options: CachePushOptions,
    verbose: bool,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let evaluator = ctx.evaluator();
    let hosts = evaluator
        .discover_hosts_degraded(flake_path, verbose)
        .await?;
    let local_hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();

    let targets = targets::select(
        hosts,
        &local_hostname,
        TargetAxes {
            target: target_args.target.as_deref(),
            tag: target_args.tag.as_deref(),
            role: target_args.role.as_deref(),
            all: target_args.all,
            scope: DefaultScope::Local,
        },
        TargetRequirement::Closure,
        "cache",
    );

    if targets.is_empty() {
        return Err(TargetSelection::unmatched(
            target_args.target.as_deref().unwrap_or("local"),
            target_args.tag.as_deref(),
            target_args.role.as_deref(),
        )
        .into());
    }

    let use_case = PushCacheUseCase::new(Arc::new(ctx));
    let reports = use_case
        .execute(&targets, flake_path, &options, verbose)
        .await?;

    if output.is_machine() {
        let failed = reports.iter().filter(|r| !r.ok).count();
        if failed > 0 {
            let error: ApiError =
                NodError::deployment(format!("{} host(s) failed during cache push", failed)).into();
            return Err(error
                .with_details(serde_json::to_value(&reports).unwrap_or(serde_json::Value::Null)));
        }
        output.emit_success(crate::application::catalog::cli_ops::STORE_PUSH, &reports)?;
        return Ok(());
    }

    println!(
        "\n{:<20} {:<12} {:<30} {}",
        "HOST".bold(),
        "STATUS".bold(),
        "CACHE URI".bold(),
        "CLOSURE PATH".bold()
    );

    let mut failed = 0;
    for r in &reports {
        let status = if r.ok {
            "✓ pushed".green()
        } else {
            failed += 1;
            "✗ failed".red()
        };

        println!(
            "{:<20} {:<12} {:<30} {}",
            r.host_name.bold(),
            status,
            r.cache_uri.cyan(),
            r.closure_path.display().to_string().dimmed()
        );

        if let Some(err) = &r.error {
            println!("      {}", err.red().dimmed());
        }
    }

    if failed > 0 {
        return Err(
            NodError::deployment(format!("{} host(s) failed during cache push", failed)).into(),
        );
    }

    Ok(())
}

mod cache_runtime_support {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use crate::application::contract::ApiError;
    use crate::application::operations::OperationsContext;
    use crate::commands::wiring;
    use crate::domain::errors::NodError;
    use crate::domain::node_config::NodeConfig;
    use crate::infrastructure::cache::RuntimeCache;
    use crate::infrastructure::identity_store::load_or_generate_node_identity;
    use crate::infrastructure::transport::{IrohBindOptions, IrohTransport};
    use nod_domain::ports::transport::TransportPort;

    pub struct CacheRuntimeGuard {
        pub runtime: RuntimeCache,
        pub ctx: OperationsContext,
        pub config: NodeConfig,
        iroh: Option<Arc<IrohTransport>>,
    }

    impl CacheRuntimeGuard {
        pub async fn shutdown(self) {
            self.runtime.shutdown().await;
            if let Some(iroh) = self.iroh {
                let _ = iroh.close().await;
            }
        }
    }

    pub fn load_node_config(path: Option<&Path>) -> Result<NodeConfig, ApiError> {
        if let Some(path) = path {
            return crate::infrastructure::config::node_config::load(path).map_err(ApiError::from);
        }
        if let Some(value) = std::env::var_os("NOD_NODE_CONFIG").filter(|value| !value.is_empty()) {
            return crate::infrastructure::config::node_config::load(Path::new(&value))
                .map_err(ApiError::from);
        }
        let default_path = Path::new("/etc/nod/node.toml");
        if default_path.is_file() {
            return crate::infrastructure::config::node_config::load(default_path)
                .map_err(ApiError::from);
        }
        Ok(NodeConfig::default())
    }

    pub async fn start(
        governance: &wiring::Governance,
        flake_path: &Path,
        node_config_path: Option<&Path>,
        output: &crate::commands::output::OutputOptions,
    ) -> Result<CacheRuntimeGuard, ApiError> {
        let config = load_node_config(node_config_path)?;
        if !config.cache.enabled {
            return Err(ApiError::config(
                "cache is disabled; set [cache] enabled = true in the node config",
            ));
        }
        let app = governance.production_with_node_config(flake_path, node_config_path)?;
        let app = wiring::with_stream_sink(app, output);
        let audit = app.audit_store().ok();
        let events = app.event_sink();
        let keypair = load_or_generate_node_identity(&config)?.map(Arc::new);
        let iroh = if config.transport.iroh.enabled {
            let keypair_ref = keypair.as_ref().ok_or_else(|| {
                ApiError::config("transport.iroh is enabled but no node identity keypair is loaded")
            })?;
            Some(
                IrohTransport::bind_with_options(
                    &config.transport.iroh,
                    keypair_ref,
                    IrohBindOptions::default(),
                )
                .await
                .map_err(|error| {
                    ApiError::config(format!("cannot start Iroh transport: {error}"))
                })?,
            )
        } else {
            None
        };
        let runtime =
            RuntimeCache::start(&config, keypair, audit, events, None, iroh.as_ref()).await?;
        let app = app
            .with_cache_service(runtime.service())
            .with_cache_peer_service(runtime.peer_service())
            .with_cache_namespace(runtime.namespace().clone())
            .with_cache_http_listen(runtime.http_addr().map(|addr| addr.to_string()));
        let ctx = OperationsContext::new(Arc::new(app), flake_path).with_verbose(output.verbose);
        Ok(CacheRuntimeGuard {
            runtime,
            ctx,
            config,
            iroh,
        })
    }

    pub fn ensure_paths(paths: &[String]) -> Result<(), ApiError> {
        if paths.is_empty() {
            return Err(ApiError::invalid_input(
                "at least one --path store path is required",
            ));
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn _unused(_: PathBuf, _: &NodError) {}
}

/// Executes `nod cache status`.
pub async fn execute_status(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    namespace: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_status, CacheStatusInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_status(&ctx, CacheStatusInput { namespace }).await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheStatus.as_str(), &report)?;
    } else {
        println!(
            "namespace {}: {} manifests, {} chunks ({} encodings), {} variants, {} pins, {} active uploads, {} conflicts",
            report.namespace,
            report.manifests,
            report.chunks,
            report.encoded_chunks,
            report.variants,
            report.pins,
            report.active_uploads,
            report.conflicts
        );
        println!(
            "storage: {} used / {} quota ({} available), pool {:?}",
            report.used_bytes, report.quota.max_bytes, report.available_bytes, report.chunk_pool
        );
        println!(
            "usage: requests={} uploaded={} served={} dedup={} gc_runs={} reclaimed={}",
            report.metrics.requests,
            report.metrics.bytes_uploaded,
            report.metrics.bytes_served,
            report.metrics.bytes_deduplicated,
            report.metrics.gc_runs,
            report.metrics.bytes_reclaimed
        );
        println!(
            "tier1b: enabled={} used={} / {} quota chunks={} manifests={} evictions={} quota_rejects={} hits={} misses={}",
            report.tier1b.enabled,
            report.tier1b.used_bytes,
            report.tier1b.effective_max_bytes,
            report.tier1b.chunks,
            report.tier1b.manifests,
            report.tier1b.evictions,
            report.tier1b.quota_rejects,
            report.tier1b.hits,
            report.tier1b.misses
        );
        println!(
            "seeding: wave={:?} rollback={} wave_preference={} hits={} misses={} ratio_bps={:?} hints={} prefetch_enabled={}",
            report.seeding.rollout_wave,
            report.seeding.rollback,
            report.seeding.wave_preference,
            report.seeding.wave_seeding_hits,
            report.seeding.wave_seeding_misses,
            report.seeding.wave_seeding_hit_ratio_bps,
            report.seeding.availability_hints,
            report.seeding.prefetch_enabled
        );
    }
    Ok(())
}

/// Executes `nod cache peers`.
pub async fn execute_peers(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    namespace: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_peers, CachePeersInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_peers(&ctx, CachePeersInput { namespace }).await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CachePeers.as_str(), &report)?;
    } else {
        println!(
            "namespace {}: {} peer(s), {} availability hint(s), staging {} / {} used, {} owned chunks",
            report.namespace,
            report.peers.len(),
            report.availability.len(),
            report.staging.used_bytes,
            report.staging.effective_max_bytes,
            report.staging.chunks
        );
        for peer in &report.peers {
            println!(
                "  peer {} {} tiers={:?} namespaces={:?} available={} max_concurrent={} max_bytes_per_sec={}",
                peer.name,
                peer.node_id,
                peer.tiers,
                peer.namespaces,
                peer.available,
                peer.max_concurrent_requests,
                peer.max_bytes_per_sec
            );
        }
        println!(
            "  tier0 enabled={} active_exports={} served_bytes={} served_chunks={} failures={}",
            report.tier0.enabled,
            report.tier0.active_exports,
            report.metrics.peer.tier0_served_bytes,
            report.metrics.peer.tier0_served_chunks,
            report.metrics.peer.tier0_failures
        );
        println!(
            "  fetch sources: tier0={}B/{} tier1={}B/{} tier1b={}B/{} tier2={}B/{} upstream={}B/{} fetched={}B/{} local_skips={}",
            report.metrics.peer.source_tier0_bytes,
            report.metrics.peer.source_tier0_chunks,
            report.metrics.peer.source_tier1_bytes,
            report.metrics.peer.source_tier1_chunks,
            report.metrics.peer.source_tier1b_bytes,
            report.metrics.peer.source_tier1b_chunks,
            report.metrics.peer.source_tier2_bytes,
            report.metrics.peer.source_tier2_chunks,
            report.metrics.peer.source_upstream_bytes,
            report.metrics.peer.source_upstream_chunks,
            report.metrics.peer.fetches,
            report.metrics.peer.imported_paths,
            report.metrics.peer.local_store_skips
        );
        println!(
            "  tier1b: enabled={} used={} / {} quota chunks={} manifests={} policy={:?} evictions={} evicted_bytes={} quota_rejects={} hits={} misses={} active_reads={}",
            report.tier1b.enabled,
            report.tier1b.used_bytes,
            report.tier1b.effective_max_bytes,
            report.tier1b.chunks,
            report.tier1b.manifests,
            report.tier1b.policy,
            report.tier1b.evictions,
            report.tier1b.evicted_bytes,
            report.tier1b.quota_rejects,
            report.tier1b.hits,
            report.tier1b.misses,
            report.tier1b.active_reads
        );
        println!(
            "  seeding: wave={:?} rollback={} wave_preference={} hits={} misses={} ratio_bps={:?} hints={} prefetch_enabled={}",
            report.seeding.rollout_wave,
            report.seeding.rollback,
            report.seeding.wave_preference,
            report.seeding.wave_seeding_hits,
            report.seeding.wave_seeding_misses,
            report.seeding.wave_seeding_hit_ratio_bps,
            report.seeding.availability_hints,
            report.seeding.prefetch_enabled
        );
        println!(
            "  fallback reasons: {:?}",
            report.metrics.peer.fallback_reasons
        );
        for load in &report.load {
            println!(
                "  load peer={} active={}/{} served={} bytes={} rate_limited={} busy={} failures={}",
                load.node_id,
                load.active_requests,
                load.max_concurrent_requests,
                load.requests_served,
                load.bytes_served,
                load.rate_limited,
                load.busy,
                load.failures
            );
        }
    }
    Ok(())
}

/// Parsed arguments for the raw `nod cache fetch` leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchCliArgs {
    pub store_path: String,
    pub deriver: Option<String>,
    pub no_closure: bool,
    pub namespace: Option<String>,
    pub approval_id: Option<String>,
    pub flake: String,
    pub node_config: Option<std::path::PathBuf>,
}

/// Parses the raw argument tail of `nod cache fetch` (kept out of the top
/// Clap enum to keep CLI parsing stack usage bounded).
pub fn parse_fetch_cli_args(args: &[String]) -> Result<FetchCliArgs, ApiError> {
    let mut store_path: Option<String> = None;
    let mut deriver: Option<String> = None;
    let mut no_closure = false;
    let mut namespace = None;
    let mut approval_id = None;
    let mut flake = ".".to_string();
    let mut node_config = None;
    let mut index = 0usize;
    while index < args.len() {
        let raw = &args[index];
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (raw.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, ApiError> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            index += 1;
            args.get(index).cloned().ok_or_else(|| {
                ApiError::invalid_input(format!("cache fetch {name} requires a value"))
            })
        };
        match flag {
            "--path" => store_path = Some(take_value("--path")?),
            "--deriver" => deriver = Some(take_value("--deriver")?),
            "--no-closure" => no_closure = true,
            "--namespace" => namespace = Some(take_value("--namespace")?),
            "--approval-id" => approval_id = Some(take_value("--approval-id")?),
            "--flake" => flake = take_value("--flake")?,
            "--node-config" => {
                node_config = Some(std::path::PathBuf::from(take_value("--node-config")?))
            }
            "--help" | "-h" => {
                return Err(ApiError::invalid_input(
                    "usage: nod cache fetch --path PATH [--deriver DRV] [--no-closure] [--namespace NAME] [--approval-id ID] [--flake PATH] [--node-config PATH]",
                ))
            }
            other => {
                return Err(ApiError::invalid_input(format!(
                    "unknown cache fetch argument `{other}`"
                )))
            }
        }
        index += 1;
    }
    let store_path =
        store_path.ok_or_else(|| ApiError::invalid_input("cache fetch requires --path"))?;
    Ok(FetchCliArgs {
        store_path,
        deriver,
        no_closure,
        namespace,
        approval_id,
        flake,
        node_config,
    })
}

/// Executes `nod cache fetch`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_cache_fetch(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    store_path: String,
    deriver: Option<String>,
    no_closure: bool,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_fetch, CacheFetchInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_fetch(
        &ctx,
        CacheFetchInput {
            namespace,
            store_path: store_path.clone(),
            deriver,
            closure: !no_closure,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheFetch.as_str(), &report)?;
    } else {
        println!(
            "fetched {} ({}): imported={} skipped_local={} chunks_fetched={} bytes_fetched={} staging_reclaimed={}",
            report.store_path,
            report.namespace,
            report.imported_paths.len(),
            report.local_store_skips,
            report.chunks_fetched,
            report.bytes_fetched,
            report.staging_bytes_reclaimed
        );
        for source in &report.sources {
            println!(
                "  source {:?} node={:?} chunks={} bytes={}",
                source.tier, source.node_id, source.chunks, source.bytes
            );
        }
    }
    Ok(())
}

/// Parsed arguments for the raw `nod cache prefetch` leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchCliArgs {
    pub paths: Vec<String>,
    pub no_closure: bool,
    pub target: String,
    pub namespace: Option<String>,
    pub approval_id: Option<String>,
    pub flake: String,
    pub node_config: Option<std::path::PathBuf>,
}

/// Parses the raw argument tail of `nod cache prefetch` (kept out of the top
/// Clap enum to keep CLI parsing stack usage bounded).
pub fn parse_prefetch_cli_args(args: &[String]) -> Result<PrefetchCliArgs, ApiError> {
    let mut parsed = PrefetchCliArgs {
        paths: Vec::new(),
        no_closure: false,
        target: "store".to_string(),
        namespace: None,
        approval_id: None,
        flake: ".".to_string(),
        node_config: None,
    };
    let mut index = 0usize;
    while index < args.len() {
        let raw = &args[index];
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (raw.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, ApiError> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            index += 1;
            args.get(index).cloned().ok_or_else(|| {
                ApiError::invalid_input(format!("cache prefetch {name} requires a value"))
            })
        };
        match flag {
            "--path" => parsed.paths.push(take_value("--path")?),
            "--no-closure" => parsed.no_closure = true,
            "--target" => parsed.target = take_value("--target")?,
            "--namespace" => parsed.namespace = Some(take_value("--namespace")?),
            "--approval-id" => parsed.approval_id = Some(take_value("--approval-id")?),
            "--flake" => parsed.flake = take_value("--flake")?,
            "--node-config" => {
                parsed.node_config = Some(std::path::PathBuf::from(take_value("--node-config")?))
            }
            "--help" | "-h" => {
                return Err(ApiError::invalid_input(
                    "usage: nod cache prefetch --path PATH [--path PATH ...] [--target store|tier1b] [--no-closure] [--namespace NAME] [--approval-id ID] [--flake PATH] [--node-config PATH]",
                ))
            }
            other => {
                return Err(ApiError::invalid_input(format!(
                    "unknown cache prefetch argument `{other}`"
                )))
            }
        }
        index += 1;
    }
    Ok(parsed)
}

/// Executes `nod cache prefetch`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_cache_prefetch(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    paths: Vec<String>,
    closure: bool,
    target: String,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_prefetch, CachePrefetchInput};
    cache_runtime_support::ensure_paths(&paths)?;
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_prefetch(
        &ctx,
        CachePrefetchInput {
            namespace,
            paths,
            closure,
            target,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CachePrefetch.as_str(), &report)?;
    } else {
        println!(
            "prefetched {} path(s) -> {} ({}): manifests={} chunks_admitted={} bytes_admitted={} chunks_fetched={} bytes_fetched={} imported={} skipped_local={} evictions={} staging_reclaimed={}",
            report.store_paths.len(),
            report.namespace,
            report.target.as_str(),
            report.manifests,
            report.chunks_admitted,
            report.bytes_admitted,
            report.chunks_fetched,
            report.bytes_fetched,
            report.imported_paths.len(),
            report.skipped_local,
            report.evictions,
            report.staging_bytes_reclaimed
        );
        for source in &report.sources {
            println!(
                "  source {:?} node={:?} chunks={} bytes={}",
                source.tier, source.node_id, source.chunks, source.bytes
            );
        }
    }
    Ok(())
}

/// Parsed arguments for the raw `nod cache keys` leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysCliArgs {
    pub action: String,
    pub namespace: Option<String>,
    pub approval_id: Option<String>,
    pub new_key: Option<String>,
    pub key: Option<String>,
    pub public_key: Option<String>,
    pub reason: Option<String>,
    pub flake: String,
    pub node_config: Option<std::path::PathBuf>,
}

/// Parses `nod cache keys` raw arguments (`status|rotate|retire|revoke`).
pub fn parse_keys_cli_args(args: &[String]) -> Result<KeysCliArgs, ApiError> {
    let mut parsed = KeysCliArgs {
        action: "status".to_string(),
        namespace: None,
        approval_id: None,
        new_key: None,
        key: None,
        public_key: None,
        reason: None,
        flake: ".".to_string(),
        node_config: None,
    };
    let mut index = 0usize;
    if let Some(first) = args.first() {
        if matches!(first.as_str(), "status" | "rotate" | "retire" | "revoke") {
            parsed.action = first.clone();
            index = 1;
        } else if !first.starts_with('-') {
            return Err(ApiError::invalid_input(format!(
                "unknown cache keys action `{first}` (expected status|rotate|retire|revoke)"
            )));
        }
    }
    while index < args.len() {
        let raw = &args[index];
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (raw.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, ApiError> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            index += 1;
            args.get(index).cloned().ok_or_else(|| {
                ApiError::invalid_input(format!("cache keys {name} requires a value"))
            })
        };
        match flag {
            "--new-key" => parsed.new_key = Some(take_value("--new-key")?),
            "--key" => parsed.key = Some(take_value("--key")?),
            "--public-key" => parsed.public_key = Some(take_value("--public-key")?),
            "--reason" => parsed.reason = Some(take_value("--reason")?),
            "--namespace" => parsed.namespace = Some(take_value("--namespace")?),
            "--approval-id" => parsed.approval_id = Some(take_value("--approval-id")?),
            "--flake" => parsed.flake = take_value("--flake")?,
            "--node-config" => {
                parsed.node_config = Some(std::path::PathBuf::from(take_value("--node-config")?))
            }
            "--help" | "-h" => {
                return Err(ApiError::invalid_input(
                    "usage: nod cache keys [status] | rotate --new-key ID | retire --key ID | revoke --key ID [--public-key KEY] [--reason WHY] [--namespace NAME] [--approval-id ID] [--flake PATH] [--node-config PATH]",
                ))
            }
            other => {
                return Err(ApiError::invalid_input(format!(
                    "unknown cache keys argument `{other}`"
                )))
            }
        }
        index += 1;
    }
    match parsed.action.as_str() {
        "rotate" if parsed.new_key.is_none() => Err(ApiError::invalid_input(
            "cache keys rotate requires --new-key",
        )),
        "retire" | "revoke" if parsed.key.is_none() => Err(ApiError::invalid_input(format!(
            "cache keys {} requires --key",
            parsed.action
        ))),
        _ => Ok(parsed),
    }
}

/// Executes `nod cache keys ...`.
pub async fn execute_keys(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    args: &KeysCliArgs,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{
        cache_key_retire, cache_key_revoke, cache_key_rotate, cache_keys, CacheKeyRetireInput,
        CacheKeyRevokeInput, CacheKeyRotateInput, CacheKeysInput,
    };
    let runtime =
        cache_runtime_support::start(governance, flake_path, args.node_config.as_deref(), output)
            .await?;
    let ctx = runtime.ctx.clone();
    let (capability, result) = match args.action.as_str() {
        "status" => (
            CapabilityId::CacheKeys,
            cache_keys(
                &ctx,
                CacheKeysInput {
                    namespace: args.namespace.clone(),
                },
            )
            .await,
        ),
        "rotate" => (
            CapabilityId::CacheKeyRotate,
            cache_key_rotate(
                &ctx,
                CacheKeyRotateInput {
                    namespace: args.namespace.clone(),
                    new_key: args.new_key.clone().unwrap_or_default(),
                    approval_id: args.approval_id.clone(),
                },
            )
            .await,
        ),
        "retire" => (
            CapabilityId::CacheKeyRetire,
            cache_key_retire(
                &ctx,
                CacheKeyRetireInput {
                    namespace: args.namespace.clone(),
                    key: args.key.clone().unwrap_or_default(),
                    approval_id: args.approval_id.clone(),
                },
            )
            .await,
        ),
        "revoke" => (
            CapabilityId::CacheKeyRevoke,
            cache_key_revoke(
                &ctx,
                CacheKeyRevokeInput {
                    namespace: args.namespace.clone(),
                    key_name: args.key.clone().unwrap_or_default(),
                    public_key: args.public_key.clone(),
                    reason: args.reason.clone().unwrap_or_else(|| "revoked".to_string()),
                    approval_id: args.approval_id.clone(),
                },
            )
            .await,
        ),
        other => {
            runtime.shutdown().await;
            return Err(ApiError::invalid_input(format!(
                "unknown cache keys action `{other}`"
            )));
        }
    };
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(capability.as_str(), &report)?;
    } else {
        println!(
            "namespace {}: signer_available={} primary={} active=[{}] retired=[{}] revoked={}",
            report.namespace,
            report.signer_available,
            report.primary_key.as_deref().unwrap_or("-"),
            report.active_keys.join(","),
            report.retired_keys.join(","),
            report.revoked_keys.len()
        );
        for key in &report.keys {
            println!(
                "  key {} active={} primary={} retired={} revoked={} loaded={} public={}",
                key.key_name,
                key.active,
                key.primary,
                key.retired,
                key.revoked,
                key.loaded,
                key.public_key
            );
        }
        for revocation in &report.revoked_keys {
            println!(
                "  revoked {} at {} reason={}",
                revocation.key_name, revocation.revoked_at, revocation.reason
            );
        }
    }
    Ok(())
}

/// Executes `nod cache push`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_cache_push(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    paths: Vec<String>,
    closure: bool,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_push, CachePushInput};
    cache_runtime_support::ensure_paths(&paths)?;
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_push(
        &ctx,
        CachePushInput {
            namespace,
            paths,
            closure,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CachePush.as_str(), &report)?;
    } else {
        for push in &report.pushes {
            println!(
                "pushed {} ({} chunks written, {} deduplicated, {} bytes, idempotent={})",
                push.store_path,
                push.chunks_written,
                push.chunks_deduplicated,
                push.bytes_stored,
                push.idempotent
            );
        }
    }
    Ok(())
}

/// Executes `nod cache verify`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_verify(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    store_paths: Vec<String>,
    skip_variants: bool,
    namespace: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_verify, CacheVerifyInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_verify(
        &ctx,
        CacheVerifyInput {
            namespace,
            store_paths,
            verify_variants: !skip_variants,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheVerify.as_str(), &report)?;
    } else {
        println!(
            "verify {}: {} (manifests={}, chunks={}, variants={}, issues={})",
            if report.ok { "ok" } else { "failed" },
            report.namespace,
            report.manifests_checked,
            report.chunks_checked,
            report.variants_checked,
            report.issues.len()
        );
        for issue in &report.issues {
            println!("  {}: {}", issue.kind, issue.detail);
        }
    }
    if report.ok {
        Ok(())
    } else {
        let failed = report.issues.len();
        Err(crate::domain::errors::NodError::artifact(
            "cache.verify_failed",
            format!("{failed} cache verification issue(s) found"),
        )
        .into())
    }
}

/// Parsed arguments for the raw `nod cache scrub` leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubCliArgs {
    pub store_paths: Vec<String>,
    pub skip_variants: bool,
    pub namespace: Option<String>,
    pub flake: String,
    pub node_config: Option<std::path::PathBuf>,
}

/// Parses the raw argument tail of `nod cache scrub` (kept out of the top
/// Clap enum to keep CLI parsing stack usage bounded).
pub fn parse_scrub_cli_args(args: &[String]) -> Result<ScrubCliArgs, ApiError> {
    let mut parsed = ScrubCliArgs {
        store_paths: Vec::new(),
        skip_variants: false,
        namespace: None,
        flake: ".".to_string(),
        node_config: None,
    };
    let mut index = 0usize;
    while index < args.len() {
        let raw = &args[index];
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (raw.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, ApiError> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            index += 1;
            args.get(index).cloned().ok_or_else(|| {
                ApiError::invalid_input(format!("cache scrub {name} requires a value"))
            })
        };
        match flag {
            "--path" => parsed.store_paths.push(take_value("--path")?),
            "--skip-variants" => parsed.skip_variants = true,
            "--namespace" => parsed.namespace = Some(take_value("--namespace")?),
            "--flake" => parsed.flake = take_value("--flake")?,
            "--node-config" => {
                parsed.node_config = Some(std::path::PathBuf::from(take_value("--node-config")?))
            }
            "--help" | "-h" => {
                return Err(ApiError::invalid_input(
                    "usage: nod cache scrub [--path PATH ...] [--skip-variants] [--namespace NAME] [--flake PATH] [--node-config PATH]",
                ))
            }
            other => {
                return Err(ApiError::invalid_input(format!(
                    "unknown cache scrub argument `{other}`"
                )))
            }
        }
        index += 1;
    }
    Ok(parsed)
}

/// Parsed arguments for the raw `nod cache repair` leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairCliArgs {
    pub store_paths: Vec<String>,
    pub skip_variants: bool,
    pub dry_run: bool,
    pub namespace: Option<String>,
    pub approval_id: Option<String>,
    pub flake: String,
    pub node_config: Option<std::path::PathBuf>,
}

/// Parses the raw argument tail of `nod cache repair` (kept out of the top
/// Clap enum to keep CLI parsing stack usage bounded).
pub fn parse_repair_cli_args(args: &[String]) -> Result<RepairCliArgs, ApiError> {
    let mut parsed = RepairCliArgs {
        store_paths: Vec::new(),
        skip_variants: false,
        dry_run: false,
        namespace: None,
        approval_id: None,
        flake: ".".to_string(),
        node_config: None,
    };
    let mut index = 0usize;
    while index < args.len() {
        let raw = &args[index];
        let (flag, inline) = match raw.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (raw.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, ApiError> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            index += 1;
            args.get(index).cloned().ok_or_else(|| {
                ApiError::invalid_input(format!("cache repair {name} requires a value"))
            })
        };
        match flag {
            "--path" => parsed.store_paths.push(take_value("--path")?),
            "--skip-variants" => parsed.skip_variants = true,
            "--dry-run" => parsed.dry_run = true,
            "--namespace" => parsed.namespace = Some(take_value("--namespace")?),
            "--approval-id" => parsed.approval_id = Some(take_value("--approval-id")?),
            "--flake" => parsed.flake = take_value("--flake")?,
            "--node-config" => {
                parsed.node_config = Some(std::path::PathBuf::from(take_value("--node-config")?))
            }
            "--help" | "-h" => {
                return Err(ApiError::invalid_input(
                    "usage: nod cache repair [--path PATH ...] [--skip-variants] [--dry-run] [--namespace NAME] [--approval-id ID] [--flake PATH] [--node-config PATH]",
                ))
            }
            other => {
                return Err(ApiError::invalid_input(format!(
                    "unknown cache repair argument `{other}`"
                )))
            }
        }
        index += 1;
    }
    Ok(parsed)
}

/// Executes `nod cache scrub`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_scrub(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    store_paths: Vec<String>,
    skip_variants: bool,
    namespace: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_scrub, CacheScrubInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_scrub(
        &ctx,
        CacheScrubInput {
            namespace,
            store_paths,
            verify_variants: !skip_variants,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheScrub.as_str(), &report)?;
    } else {
        println!(
            "scrub {}: {} (manifests={}, chunks={}, variants={}, issues={}, orphan_manifests={}, orphan_chunks={})",
            if report.ok { "ok" } else { "issues" },
            report.namespace,
            report.manifests_checked,
            report.chunks_checked,
            report.variants_checked,
            report.issues.len(),
            report.orphan_manifest_objects,
            report.orphan_chunk_objects
        );
        for issue in &report.issues {
            println!("  {}: {}", issue.kind, issue.detail);
        }
    }
    if report.ok {
        Ok(())
    } else {
        let failed = report.issues.len();
        Err(crate::domain::errors::NodError::artifact(
            "cache.scrub_failed",
            format!("{failed} cache scrub issue(s) found"),
        )
        .into())
    }
}

/// Executes `nod cache repair`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_repair(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    store_paths: Vec<String>,
    skip_variants: bool,
    dry_run: bool,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_repair, CacheRepairInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_repair(
        &ctx,
        CacheRepairInput {
            namespace,
            store_paths,
            verify_variants: !skip_variants,
            dry_run,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheRepair.as_str(), &report)?;
    } else {
        println!(
            "repair {} {}: {} (issues={}, manifests_rewritten={}, variants_removed={}, quarantined={}, deleted={}, unavailable={}, bytes={})",
            if report.dry_run { "plan" } else { "executed" },
            report.namespace,
            if report.ok { "ok" } else { "issues-remain" },
            report.issues.len(),
            report.repaired_manifests,
            report.removed_variants,
            report.quarantined_objects,
            report.deleted_objects,
            report.unavailable_paths.len(),
            report.bytes_reclaimed
        );
        for issue in &report.issues {
            println!("  {}: {}", issue.kind, issue.detail);
        }
    }
    if report.dry_run || report.ok {
        Ok(())
    } else {
        Err(crate::domain::errors::NodError::artifact(
            "cache.repair_failed",
            "cache repair completed with unresolved issues",
        )
        .into())
    }
}

/// Executes `nod cache gc`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_gc(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    dry_run: bool,
    grace_secs: Option<u64>,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_gc, CacheGcInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_gc(
        &ctx,
        CacheGcInput {
            namespace,
            dry_run,
            grace_secs,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheGc.as_str(), &report)?;
    } else {
        println!(
            "gc {} namespace {}: manifests={} chunks={} variants={} bytes={} (reclaimable={})",
            if report.executed {
                "executed"
            } else {
                "dry-run"
            },
            report.plan.namespace,
            report.manifests_removed,
            report.chunks_removed,
            report.variants_removed,
            report.bytes_reclaimed,
            report.plan.bytes_reclaimable
        );
        for retained in &report.plan.retained {
            println!("  retained {} ({})", retained.store_path, retained.reason);
        }
        for candidate in &report.plan.manifests {
            println!("  collect manifest {}", candidate.store_path);
        }
    }
    Ok(())
}

/// Executes `nod cache pin`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_pin(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    store_path: String,
    no_closure: bool,
    owner: Option<String>,
    kind: String,
    ttl_secs: Option<u64>,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_pin, CachePinInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_pin(
        &ctx,
        CachePinInput {
            namespace,
            store_path,
            closure: !no_closure,
            owner,
            kind,
            ttl_secs,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CachePin.as_str(), &report)?;
    } else {
        for pin in &report.pins {
            println!("pinned {} ({})", pin.store_path, pin.id);
        }
    }
    Ok(())
}

/// Executes `nod cache unpin`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_unpin(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    ids: Vec<uuid::Uuid>,
    store_path: Option<String>,
    owner: Option<String>,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_unpin, CacheUnpinInput};
    if ids.is_empty() && store_path.is_none() && owner.is_none() {
        return Err(ApiError::invalid_input(
            "unpin requires --id, --path or --owner",
        ));
    }
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_unpin(
        &ctx,
        CacheUnpinInput {
            namespace,
            ids,
            store_path,
            owner,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheUnpin.as_str(), &report)?;
    } else {
        println!("removed {} pin(s)", report.removed);
    }
    Ok(())
}

/// Executes `nod cache export`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_export(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    destination: std::path::PathBuf,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_export, CacheExportInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_export(
        &ctx,
        CacheExportInput {
            namespace,
            destination,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheExport.as_str(), &report)?;
    } else {
        println!(
            "exported namespace {} to {}: manifests={} chunks={} variants={} bytes={}",
            report.namespace,
            report.destination,
            report.manifests,
            report.chunks,
            report.variants,
            report.bytes
        );
    }
    Ok(())
}

/// Executes `nod cache delete`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_delete(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    store_paths: Vec<String>,
    delete_namespace: bool,
    reason: String,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_delete, CacheDeleteInput};
    if store_paths.is_empty() && !delete_namespace {
        return Err(ApiError::invalid_input(
            "delete requires --path or --namespace-delete",
        ));
    }
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_delete(
        &ctx,
        CacheDeleteInput {
            namespace,
            store_paths,
            delete_namespace,
            reason,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheDelete.as_str(), &report)?;
    } else {
        println!(
            "deleted {} path(s) from namespace {} (manifests={}, chunks={}, bytes={}, tombstones={})",
            report.paths_deleted.len(),
            report.namespace,
            report.manifests_removed,
            report.chunks_removed,
            report.bytes_reclaimed,
            report.tombstones.len()
        );
    }
    Ok(())
}

/// Executes `nod cache rebuild-index`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_rebuild_index(
    governance: &crate::commands::wiring::Governance,
    flake_path: &Path,
    reset: bool,
    namespace: Option<String>,
    approval_id: Option<String>,
    node_config_path: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    use crate::application::catalog::CapabilityId;
    use crate::application::operations::cache::{cache_rebuild_index, CacheRebuildInput};
    let runtime =
        cache_runtime_support::start(governance, flake_path, node_config_path, output).await?;
    let ctx = runtime.ctx.clone();
    let result = cache_rebuild_index(
        &ctx,
        CacheRebuildInput {
            namespace,
            reset,
            approval_id,
        },
    )
    .await;
    runtime.shutdown().await;
    let report = result?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CacheRebuildIndex.as_str(), &report)?;
    } else {
        println!(
            "rebuilt index for {}: manifests={} chunks={} invalid={} reset={}",
            report.namespace,
            report.manifests_recovered,
            report.chunks_recovered,
            report.invalid_objects,
            report.reset
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::cache::{CachePushReport, StoreOptimizeReport};
    use crate::domain::generation::{
        CopyOptions, CopyReport, GcOptions, GcReport, SystemGeneration,
    };
    use crate::domain::health::DeploymentReport;
    use crate::domain::host::HostEntity;
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use crate::domain::ports::store::StorePort;
    use async_trait::async_trait;
    use mockall::mock;
    use std::path::PathBuf;

    mock! {
        FakeEvaluator {}
        #[async_trait]
        impl EvaluatorPort for FakeEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a crate::domain::host::BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
        }
    }

    mock! {
        FakeDeployer {}
        #[async_trait]
        impl DeployerPort for FakeDeployer {
            async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;
            async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;
        }
    }

    mock! {
        FakeStorePort {}
        #[async_trait]
        impl StorePort for FakeStorePort {
            async fn list_generations(&self, host: &HostEntity) -> Result<Vec<SystemGeneration>, NodError>;
            async fn collect_garbage(&self, host: &HostEntity, options: &GcOptions) -> Result<GcReport, NodError>;
            async fn copy_closure(&self, host: &HostEntity, closure: &Path, options: &CopyOptions) -> Result<CopyReport, NodError>;
            async fn optimize_store(&self, host: &HostEntity) -> Result<StoreOptimizeReport, NodError>;
            async fn push_cache(&self, host: &HostEntity, closure: &Path, cache_uri: &str) -> Result<CachePushReport, NodError>;
        }
    }

    #[test]
    fn fetch_cli_parser_handles_deriver_and_validation() {
        let parsed = parse_fetch_cli_args(&[
            "--path".into(),
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            "--deriver=/nix/store/1123456789abcdfghijklmnpqrsvwxyz-root.drv".into(),
            "--no-closure".into(),
            "--namespace".into(),
            "acme".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed.store_path,
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root"
        );
        assert_eq!(
            parsed.deriver.as_deref(),
            Some("/nix/store/1123456789abcdfghijklmnpqrsvwxyz-root.drv")
        );
        assert!(parsed.no_closure);
        assert_eq!(parsed.namespace.as_deref(), Some("acme"));
        assert!(parse_fetch_cli_args(&[]).is_err());
        assert!(parse_fetch_cli_args(&["--path".into()]).is_err());
        assert!(parse_fetch_cli_args(&["--bogus".into()]).is_err());
    }

    #[test]
    fn scrub_and_repair_cli_parsers_handle_flags_and_validation() {
        let scrub = parse_scrub_cli_args(&[
            "--path=/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            "--path".into(),
            "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-other".into(),
            "--skip-variants".into(),
            "--namespace".into(),
            "acme".into(),
            "--flake=/tmp/flake".into(),
            "--node-config".into(),
            "/tmp/node.toml".into(),
        ])
        .unwrap();
        assert_eq!(scrub.store_paths.len(), 2);
        assert!(scrub.skip_variants);
        assert_eq!(scrub.namespace.as_deref(), Some("acme"));
        assert_eq!(scrub.flake, "/tmp/flake");
        assert_eq!(scrub.node_config, Some(PathBuf::from("/tmp/node.toml")));
        assert!(parse_scrub_cli_args(&["--bogus".into()]).is_err());
        assert!(parse_scrub_cli_args(&["--namespace".into()]).is_err());

        let repair = parse_repair_cli_args(&[
            "--path".into(),
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            "--dry-run".into(),
            "--skip-variants".into(),
            "--approval-id=appr-1".into(),
        ])
        .unwrap();
        assert_eq!(repair.store_paths.len(), 1);
        assert!(repair.dry_run);
        assert!(repair.skip_variants);
        assert_eq!(repair.approval_id.as_deref(), Some("appr-1"));
        assert!(parse_repair_cli_args(&["--bogus".into()]).is_err());
        assert!(parse_repair_cli_args(&["--approval-id".into()]).is_err());
    }

    #[test]
    fn keys_cli_parser_handles_actions_and_validation() {
        let parsed = parse_keys_cli_args(&[]).unwrap();
        assert_eq!(parsed.action, "status");
        let parsed = parse_keys_cli_args(&[
            "rotate".into(),
            "--new-key".into(),
            "key-new-2".into(),
            "--approval-id=approval-1".into(),
            "--namespace".into(),
            "default".into(),
        ])
        .unwrap();
        assert_eq!(parsed.action, "rotate");
        assert_eq!(parsed.new_key.as_deref(), Some("key-new-2"));
        assert_eq!(parsed.approval_id.as_deref(), Some("approval-1"));
        let parsed = parse_keys_cli_args(&[
            "revoke".into(),
            "--key".into(),
            "key-old-1".into(),
            "--public-key".into(),
            "key-old-1:AAAA".into(),
            "--reason".into(),
            "compromised".into(),
        ])
        .unwrap();
        assert_eq!(parsed.action, "revoke");
        assert_eq!(parsed.key.as_deref(), Some("key-old-1"));
        assert_eq!(parsed.reason.as_deref(), Some("compromised"));
        assert!(parse_keys_cli_args(&["rotate".into()]).is_err());
        assert!(parse_keys_cli_args(&["retire".into()]).is_err());
        assert!(parse_keys_cli_args(&["revoke".into()]).is_err());
        assert!(parse_keys_cli_args(&["unknown".into()]).is_err());
        assert!(parse_keys_cli_args(&["status".into(), "--unknown".into()]).is_err());
    }

    #[tokio::test]
    async fn cache_push_command_runs_successfully() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("yorke", "127.0.0.1", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-closure")));

        let mut store_mock = MockFakeStorePort::new();
        store_mock
            .expect_push_cache()
            .returning(|host, closure, uri| {
                Ok(crate::domain::cache::CachePushReport {
                    host_name: host.name.clone(),
                    closure_path: closure.to_path_buf(),
                    cache_uri: uri.to_string(),
                    ok: true,
                    error: None,
                })
            });

        let store_arc = Arc::new(store_mock);
        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_stores(store_arc.clone(), store_arc);

        let options = CachePushOptions {
            cache_uri: Some("s3://test-cache".to_string()),
            dry_run: false,
            concurrency: 1,
        };

        let res = execute_push(
            ctx,
            Path::new("."),
            &TargetArgs::default(),
            options,
            false,
            &OutputOptions::human(),
        )
        .await;
        assert!(res.is_ok());
    }
}
