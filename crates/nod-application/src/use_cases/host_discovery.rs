//! Shared host discovery for sync, status and self-check paths.
//!
//! Flake metadata is the base tier; when a config store is bound, its merged
//! `.nod.toml` overrides are materialized onto every discovered host before
//! selection/inspection so the ADR-004 cascade (CLI > `.nod.toml` > flake >
//! defaults) holds on every sync/reconciler/status/self-check path.

use std::path::Path;

use crate::context::AppContext;
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;

/// Discovers hosts (degraded mode) and applies bound config-store overrides.
pub async fn discover_hosts_with_config(
    ctx: &AppContext,
    flake_path: &Path,
    verbose: bool,
) -> Result<Vec<HostEntity>, NodError> {
    let hosts = ctx
        .evaluator()
        .discover_hosts_degraded(flake_path, verbose)
        .await?;
    let Some(store) = ctx.config_store_opt() else {
        return Ok(hosts);
    };
    let mut staged = Vec::with_capacity(hosts.len());
    for host in hosts {
        staged.push(store.apply_to(host).await?);
    }
    Ok(staged)
}
