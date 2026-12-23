//! `nod secrets` command: pre-flight secret verification and fleet rekeying (ADR-018).

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::selection::{DefaultScope, TargetAxes, TargetRequirement, TargetSelection};
use crate::application::use_cases::check_secrets::CheckSecretsUseCase;
use crate::application::use_cases::rekey_secrets::RekeySecretsUseCase;
use crate::commands::output::OutputOptions;
use crate::commands::targets;
use crate::config::options::TargetArgs;
use crate::domain::errors::NodError;
use crate::domain::secret::RekeyOptions;

pub async fn execute_check(
    ctx: AppContext,
    flake_path: &Path,
    target_args: &TargetArgs,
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
        TargetRequirement::Reachability,
        "secret",
    );

    if targets.is_empty() {
        return Err(TargetSelection::unmatched(
            target_args.target.as_deref().unwrap_or("local"),
            target_args.tag.as_deref(),
            target_args.role.as_deref(),
        )
        .into());
    }

    let use_case = CheckSecretsUseCase::new(Arc::new(ctx));
    let reports = use_case.execute(&targets, flake_path).await?;

    let failed_total = reports.iter().filter(|r| !r.valid).count();
    if output.is_machine() {
        if failed_total > 0 {
            let error: ApiError = NodError::secret(format!(
                "{} host(s) contain invalid or undecryptable secrets",
                failed_total
            ))
            .into();
            return Err(error
                .with_details(serde_json::to_value(&reports).unwrap_or(serde_json::Value::Null)));
        }
        output.emit_success(
            crate::application::catalog::cli_ops::SECRETS_CHECK,
            &reports,
        )?;
        return Ok(());
    }

    let mut failed_hosts = 0;
    for r in &reports {
        let status = if r.valid {
            "✓ valid".green()
        } else {
            failed_hosts += 1;
            "✗ invalid".red()
        };

        println!(
            "\n{} ({}, {} secret(s)) — {}",
            r.host_name.bold(),
            r.provider.to_string().cyan(),
            r.secrets_count,
            status
        );

        for detail in &r.details {
            let secret_status = if detail.decryptable {
                "✓ decryptable".green()
            } else {
                "✗ failed".red()
            };

            println!(
                "  • {:<30} {:<15} {}",
                detail.name,
                secret_status,
                detail.path.display().to_string().dimmed()
            );

            if let Some(err) = &detail.error {
                println!("      {}", err.red().dimmed());
            }
        }
    }

    if failed_hosts > 0 {
        return Err(NodError::secret(format!(
            "{} host(s) contain invalid or undecryptable secrets",
            failed_hosts
        ))
        .into());
    }

    Ok(())
}

pub async fn execute_rekey(
    ctx: AppContext,
    flake_path: &Path,
    target_args: &TargetArgs,
    options: RekeyOptions,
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
        TargetRequirement::Reachability,
        "secret",
    );

    if targets.is_empty() {
        return Err(TargetSelection::unmatched(
            target_args.target.as_deref().unwrap_or("local"),
            target_args.tag.as_deref(),
            target_args.role.as_deref(),
        )
        .into());
    }

    let use_case = RekeySecretsUseCase::new(Arc::new(ctx));
    let reports = use_case.execute(&targets, flake_path, &options).await?;

    let failed_total = reports.iter().filter(|r| !r.ok).count();
    if output.is_machine() {
        if failed_total > 0 {
            let error: ApiError = NodError::secret(format!(
                "{} host(s) failed during secret rekeying",
                failed_total
            ))
            .into();
            return Err(error
                .with_details(serde_json::to_value(&reports).unwrap_or(serde_json::Value::Null)));
        }
        output.emit_success(
            crate::application::catalog::cli_ops::SECRETS_REKEY,
            &reports,
        )?;
        return Ok(());
    }

    let mut failed_hosts = 0;
    for r in &reports {
        let status = if r.ok {
            "✓ rekeyed".green()
        } else {
            failed_hosts += 1;
            "✗ failed".red()
        };

        println!(
            "\n{} ({}, {} file(s)) — {}",
            r.host_name.bold(),
            r.provider.to_string().cyan(),
            r.files_rekeyed.len(),
            status
        );

        for path in &r.files_rekeyed {
            println!("  • {}", path.display().to_string().dimmed());
        }

        if let Some(err) = &r.error {
            println!("      {}", err.red().dimmed());
        }
    }

    if failed_hosts > 0 {
        return Err(NodError::secret(format!(
            "{} host(s) failed during secret rekeying",
            failed_hosts
        ))
        .into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::health::DeploymentReport;
    use crate::domain::host::HostEntity;
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use crate::domain::ports::secret::SecretPort;
    use crate::domain::secret::{RekeyReport, SecretBackendId, SecretCheckReport};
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
        FakeSecretPort {}
        #[async_trait]
        impl SecretPort for FakeSecretPort {
            async fn check_secrets(&self, host: &HostEntity, flake_path: &Path) -> Result<SecretCheckReport, NodError>;
            async fn rekey_secrets(&self, host: &HostEntity, flake_path: &Path, options: &RekeyOptions) -> Result<RekeyReport, NodError>;
        }
    }

    #[tokio::test]
    async fn check_secrets_command_runs_successfully() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("yorke", "127.0.0.1", true)]));

        let mut secret = MockFakeSecretPort::new();
        secret.expect_check_secrets().returning(|host, _| {
            Ok(SecretCheckReport {
                host_name: host.name.clone(),
                provider: SecretBackendId::none(),
                secrets_count: 0,
                valid: true,
                details: Vec::new(),
            })
        });

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_secret_port(Arc::new(secret));

        let res = execute_check(
            ctx,
            Path::new("."),
            &TargetArgs::default(),
            false,
            &OutputOptions::human(),
        )
        .await;
        assert!(res.is_ok());
    }
}
