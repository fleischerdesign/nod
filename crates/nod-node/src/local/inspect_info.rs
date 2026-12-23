//! `InspectInfoUseCase`: aggregate static and live diagnostics per host (ADR-016).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::process::Command;

use serde_json::json;

use nod_application::build_placement::effective_build_host;
use nod_application::context::AppContext;
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::info::HostInfo;

/// Use case that inspects configuration metadata and live telemetry per host.
pub struct InspectInfoUseCase {
    ctx: Arc<AppContext>,
}

impl InspectInfoUseCase {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    pub async fn execute(
        &self,
        targets: &[HostEntity],
        _flake_path: &Path,
    ) -> Result<Vec<HostInfo>, NodError> {
        let mut results = Vec::with_capacity(targets.len());
        for host in targets {
            let deployer = self.ctx.deployer_for(host);
            let is_reachable = deployer.check_reachability(host).await.unwrap_or(false);
            let mut active_generation = None;
            let mut current_closure = None;
            let mut booted_closure = None;
            let mut kernel_version = None;
            let mut uptime = None;
            let mut health_status = None;

            if is_reachable {
                current_closure = deployer.current_closure(host).await.ok().flatten();
                if let Ok(store) = self.ctx.store_for(host) {
                    if let Ok(generations) = store.list_generations(host).await {
                        active_generation = generations
                            .iter()
                            .find(|generation| generation.is_current)
                            .map(|generation| generation.generation);
                    }
                }
                if host.is_self {
                    let booted = Path::new("/run/booted-system");
                    if booted.exists() {
                        booted_closure = std::fs::canonicalize(booted).ok();
                    }
                    if let Ok(output) = Command::new("uname").arg("-r").output().await {
                        if output.status.success() {
                            kernel_version =
                                Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
                        }
                    }
                    if let Ok(output) = Command::new("uptime").arg("-p").output().await {
                        if output.status.success() {
                            uptime =
                                Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
                        }
                    }
                    if let Ok(output) = Command::new("systemctl")
                        .arg("is-system-running")
                        .output()
                        .await
                    {
                        health_status =
                            Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
                    }
                } else if let Ok(value) = self
                    .ctx
                    .execute_capability_for(
                        host,
                        builtin::EXEC_STATUS,
                        json!({ "kind": "info", "host": host }),
                        None,
                    )
                    .await
                {
                    if current_closure.is_none() {
                        current_closure = value
                            .get("current_closure")
                            .and_then(serde_json::Value::as_str)
                            .map(PathBuf::from);
                    }
                    booted_closure = value
                        .get("booted_closure")
                        .and_then(serde_json::Value::as_str)
                        .map(PathBuf::from);
                    kernel_version = value
                        .get("kernel_version")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned);
                    uptime = value
                        .get("uptime")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned);
                    health_status = value
                        .get("health_status")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned);
                }
            }

            results.push(HostInfo {
                host_name: host.name.clone(),
                target_host: host.peer_endpoint.clone(),
                is_self: host.is_self,
                roles: host.roles.clone(),
                tags: host.tags.clone(),
                builder: effective_build_host(&self.ctx, host)
                    .await
                    .unwrap_or_else(|_| host.nod_config.build.build_host.clone()),
                active_generation,
                current_closure,
                booted_closure,
                kernel_version,
                uptime,
                health_status,
            });
        }
        Ok(results)
    }
}
