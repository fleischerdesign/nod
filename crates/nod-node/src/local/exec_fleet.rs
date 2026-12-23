//! `ExecFleetUseCase`: run an argv-only `exec.command` capability across a
//! resolved fleet, bounded by the ADR-005 concurrency policy.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use nod_application::context::AppContext;
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;

/// Exit code reported for a host that never started because `--fail-fast`
/// aborted the run after an earlier host failed.
pub const EXEC_SKIPPED_EXIT_CODE: i32 = -1;

/// The per-host result of a remote command execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub host_name: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub success: bool,
}

impl ExecResult {
    pub fn new(
        host_name: impl Into<String>,
        exit_code: i32,
        stdout: String,
        stderr: String,
        duration_ms: u64,
        success: bool,
    ) -> Self {
        Self {
            host_name: host_name.into(),
            exit_code,
            stdout,
            stderr,
            duration_ms,
            success,
        }
    }

    pub fn skipped(host_name: impl Into<String>) -> Self {
        Self {
            host_name: host_name.into(),
            exit_code: EXEC_SKIPPED_EXIT_CODE,
            stdout: String::new(),
            stderr: "aborted by --fail-fast".to_string(),
            duration_ms: 0,
            success: false,
        }
    }

    pub fn is_skipped(&self) -> bool {
        self.exit_code == EXEC_SKIPPED_EXIT_CODE
    }
}

/// Fleet command capability executor.
pub struct ExecFleetUseCase {
    ctx: Arc<AppContext>,
}

impl ExecFleetUseCase {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    pub async fn execute(
        &self,
        hosts: Vec<HostEntity>,
        command: Vec<String>,
        concurrency: usize,
        sudo: bool,
        fail_fast: bool,
        approval_id: Option<String>,
    ) -> Result<Vec<ExecResult>, NodError> {
        if hosts.is_empty() {
            return Err(NodError::config("no hosts targeted for remote execution"));
        }
        if command.is_empty() {
            return Err(NodError::config(
                "no command supplied; pass the command after `--`",
            ));
        }
        if concurrency == 0 {
            return Err(NodError::config("--concurrency must be at least 1"));
        }
        let mut argv = Vec::with_capacity(command.len() + 1);
        if sudo {
            argv.push("sudo".to_string());
        }
        argv.extend(command);

        let sem = Arc::new(Semaphore::new(concurrency));
        let abort = Arc::new(AtomicBool::new(false));
        let mut set = JoinSet::<ExecResult>::new();
        for host in hosts {
            let sem_c = sem.clone();
            let abort_c = abort.clone();
            let argv_c = argv.clone();
            let approval_c = approval_id.clone();
            let ctx_c = self.ctx.clone();
            set.spawn(async move {
                run_one(ctx_c, host, argv_c, approval_c, fail_fast, sem_c, abort_c).await
            });
        }
        Ok(set.join_all().await)
    }
}

async fn run_one(
    ctx: Arc<AppContext>,
    host: HostEntity,
    argv: Vec<String>,
    approval_id: Option<String>,
    fail_fast: bool,
    sem: Arc<Semaphore>,
    abort: Arc<AtomicBool>,
) -> ExecResult {
    let acquired = sem.acquire().await;
    if acquired.is_err() {
        return ExecResult::new(
            host.name.clone(),
            1,
            String::new(),
            "failed to acquire the concurrency permit".to_string(),
            0,
            false,
        );
    }
    let _permit = acquired.unwrap();
    if fail_fast && abort.load(Ordering::Relaxed) {
        return ExecResult::skipped(host.name.clone());
    }
    let start = Instant::now();
    let result = match ctx
        .execute_capability_for(
            &host,
            builtin::EXEC_COMMAND,
            json!({ "argv": argv, "approval_id": approval_id }),
            None,
        )
        .await
    {
        Ok(value) => {
            let exit_code = value
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(-1) as i32;
            let stdout = value
                .get("stdout")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let stderr = value
                .get("stderr")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let duration_ms = value
                .get("duration_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| elapsed_ms(start));
            let success = value
                .get("success")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(exit_code == 0);
            ExecResult::new(
                host.name.clone(),
                exit_code,
                stdout,
                stderr,
                duration_ms,
                success,
            )
        }
        Err(error) => ExecResult::new(
            host.name.clone(),
            1,
            String::new(),
            error.to_string(),
            elapsed_ms(start),
            false,
        ),
    };
    if fail_fast && !result.success {
        abort.store(true, Ordering::Relaxed);
    }
    result
}

fn elapsed_ms(start: Instant) -> u64 {
    let elapsed = start.elapsed();
    elapsed.as_secs() * 1000 + elapsed.subsec_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_results_carry_the_documented_sentinel() {
        let result = ExecResult::skipped("web-01");
        assert!(result.is_skipped());
        assert_eq!(result.exit_code, EXEC_SKIPPED_EXIT_CODE);
        assert!(!result.success);
        assert!(result.stderr.contains("--fail-fast"));
    }

    #[tokio::test]
    async fn empty_fleet_and_empty_command_are_config_errors() {
        let ctx = Arc::new(AppContext::new(
            Arc::new(nod_infrastructure::nix::cli_evaluator::NixCliEvaluator::new()),
            Arc::new(nod_infrastructure::deployment::local_deployer::LocalDeployer::new()),
            Arc::new(nod_infrastructure::deployment::local_deployer::LocalDeployer::new()),
        ));
        let use_case = ExecFleetUseCase::new(ctx);
        assert!(use_case
            .execute(vec![], vec!["true".into()], 1, false, false, None)
            .await
            .is_err());
        assert!(use_case
            .execute(
                vec![HostEntity::new("h", "local", true)],
                vec![],
                1,
                false,
                false,
                None
            )
            .await
            .is_err());
    }
}
