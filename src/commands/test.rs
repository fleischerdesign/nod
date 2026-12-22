//! `nod test` command: run `switch-to-configuration test` on one host or a
//! fleet without fully activating the new configuration. Delegates rollout to
//! `DeployFleetUseCase` (ADR-005, ADR-006, ADR-010).

use std::path::Path;

use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::commands::lifecycle::{execute_lifecycle, LifecycleParams};
use crate::commands::output::OutputOptions;
use crate::domain::plan::DeploymentAction;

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
    concurrency: Option<usize>,
    strategy: Option<&str>,
    batch_size: Option<usize>,
    fail_fast: bool,
    auto_rollback: bool,
    plan_hash: Option<&str>,
    approval_id: Option<&str>,
    canary_hold_secs: u64,
    require_canary_healthy: bool,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let flake_path = flake_path.unwrap_or_else(|| Path::new("."));
    let concurrency = concurrency.unwrap_or(4);
    let strategy = strategy.unwrap_or("batch");
    let batch_size = batch_size.unwrap_or(0);

    execute_lifecycle(
        ctx,
        flake_path,
        DeploymentAction::Test,
        LifecycleParams {
            target,
            tag,
            role,
            all,
            dry_run: false,
            concurrency,
            strategy,
            batch_size,
            fail_fast,
            auto_rollback,
            plan_hash,
            approval_id,
            canary_hold_secs,
            require_canary_healthy,
            verbose,
            quiet,
        },
        output,
    )
    .await
}
