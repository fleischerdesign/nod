//! `nod iso` command: build bootable installer ISO/image (ADR-021).

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::use_cases::generate_iso::GenerateIsoUseCase;
use crate::commands::output::OutputOptions;
use crate::domain::errors::NodError;
use crate::domain::host::HostEntity;
use crate::domain::provision::{iso_build_attr, IsoOptions};

/// Remediation hint for raw/qcow failures when the host does not enable the
/// self-installing device image module (ADR-096). ISO builds keep the
/// historical isoImage path and never get the hint.
fn device_image_hint(target_format: &str, host: &HostEntity) -> Option<&'static str> {
    if matches!(target_format, "raw-efi" | "qcow2") && !host.nod_config.device_image.enable {
        Some("set nod.deviceImage.enable = true or provide your own image module")
    } else {
        None
    }
}

pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    target_name: Option<&str>,
    options: IsoOptions,
    verbose: bool,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    // Refuse unsupported formats before host discovery invokes Nix evaluation.
    iso_build_attr(&options.target_format)?;

    let evaluator = ctx.evaluator();
    let hosts = evaluator.discover_hosts(flake_path, verbose).await?;

    let host = if let Some(name) = target_name {
        hosts.into_iter().find(|h| h.name == name).ok_or_else(|| {
            NodError::not_found(format!(
                "host '{}' not found in flake '{}'",
                name,
                flake_path.display()
            ))
        })?
    } else {
        hosts
            .into_iter()
            .next()
            .unwrap_or_else(|| HostEntity::new("installer", "127.0.0.1", true))
    };

    if !output.is_machine() {
        println!(
            "Building bootable {} for host '{}'...",
            options.target_format.cyan(),
            host.name.bold()
        );
    }

    let use_case = GenerateIsoUseCase::new(Arc::new(ctx));
    let report = use_case.execute(&host, flake_path, &options).await?;
    let hint = device_image_hint(&options.target_format, &host);

    if output.is_machine() {
        if report.ok {
            output.emit_success(crate::application::catalog::cli_ops::ISO, &report)?;
            return Ok(());
        }
        let error: ApiError = NodError::build_failure(
            report.host_name.clone(),
            report.error.clone().unwrap_or_default(),
        )
        .into();
        let error = error.with_optional_details(Some(
            serde_json::to_value(&report).unwrap_or(serde_json::Value::Null),
        ));
        let error = match hint {
            Some(hint) => error.with_hint(hint),
            None => error,
        };
        return Err(error);
    }

    if report.ok {
        println!(
            "\n{} Bootable image built successfully:\n  {}",
            "✓".green().bold(),
            report.out_path.display().to_string().bold().cyan()
        );
    } else {
        println!(
            "\n{} Image build failed: {}",
            "✗".red().bold(),
            report.error.as_deref().unwrap_or("unknown error").red()
        );
        let error: ApiError =
            NodError::build_failure(report.host_name, report.error.unwrap_or_default()).into();
        return Err(match hint {
            Some(hint) => error.with_hint(hint),
            None => error,
        });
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
    use crate::domain::ports::iso_builder::IsoBuilderPort;
    use crate::domain::provision::IsoReport;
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
        FakeIsoBuilderPort {}
        #[async_trait]
        impl IsoBuilderPort for FakeIsoBuilderPort {
            async fn build_iso(&self, host: &HostEntity, flake_path: &Path, options: &IsoOptions) -> Result<IsoReport, NodError>;
        }
    }

    #[tokio::test]
    async fn iso_command_runs_successfully() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("installer", "127.0.0.1", true)]));

        let mut prov = MockFakeIsoBuilderPort::new();
        prov.expect_build_iso().returning(|host, _, options| {
            assert_eq!(options.target_format, "iso");
            Ok(IsoReport {
                host_name: host.name.clone(),
                out_path: PathBuf::from("/nix/store/iso-output.iso"),
                ok: true,
                error: None,
            })
        });

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_iso_builder(Arc::new(prov));

        let res = execute(
            ctx,
            Path::new("."),
            Some("installer"),
            IsoOptions::default(),
            false,
            &OutputOptions::human(),
        )
        .await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn iso_command_passes_requested_format_to_builder() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("installer", "127.0.0.1", true)]));

        let mut prov = MockFakeIsoBuilderPort::new();
        prov.expect_build_iso().returning(|host, _, options| {
            assert_eq!(options.target_format, "qcow2");
            Ok(IsoReport {
                host_name: host.name.clone(),
                out_path: PathBuf::from("/nix/store/disk.qcow2"),
                ok: true,
                error: None,
            })
        });

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_iso_builder(Arc::new(prov));

        let res = execute(
            ctx,
            Path::new("."),
            Some("installer"),
            IsoOptions {
                target_format: "qcow2".to_string(),
            },
            false,
            &OutputOptions::human(),
        )
        .await;
        assert!(res.is_ok());
    }

    async fn failing_build_for(host: HostEntity, target_format: &str) -> Result<(), ApiError> {
        let host_for_eval = host.clone();
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(move |_, _| Ok(vec![host_for_eval.clone()]));

        let mut prov = MockFakeIsoBuilderPort::new();
        prov.expect_build_iso().times(1).returning(|host, _, _| {
            Ok(IsoReport {
                host_name: host.name.clone(),
                out_path: PathBuf::new(),
                ok: false,
                error: Some("attribute 'raw' missing".to_string()),
            })
        });

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_iso_builder(Arc::new(prov));

        execute(
            ctx,
            Path::new("."),
            Some(&host.name),
            IsoOptions {
                target_format: target_format.to_string(),
            },
            false,
            &OutputOptions::human(),
        )
        .await
    }

    #[tokio::test]
    async fn iso_raw_or_qcow_failure_hints_device_image_when_disabled() {
        let host = HostEntity::new("installer", "127.0.0.1", true);
        assert!(!host.nod_config.device_image.enable);
        for format in ["raw-efi", "qcow2"] {
            let error = failing_build_for(host.clone(), format)
                .await
                .expect_err("build failure must surface");
            assert!(
                error
                    .body
                    .hint
                    .as_deref()
                    .unwrap_or_default()
                    .contains("set nod.deviceImage.enable = true or provide your own image module"),
                "format {format}: hint missing in {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn iso_failure_does_not_hint_for_iso_or_enabled_device_image() {
        let mut enabled = HostEntity::new("installer", "127.0.0.1", true);
        enabled.nod_config.device_image.enable = true;

        let qcow_error = failing_build_for(enabled.clone(), "qcow2")
            .await
            .expect_err("build failure must surface");
        assert!(qcow_error.body.hint.is_none());

        let iso_error = failing_build_for(HostEntity::new("installer", "127.0.0.1", true), "iso")
            .await
            .expect_err("build failure must surface");
        assert!(iso_error.body.hint.is_none());
    }

    #[tokio::test]
    async fn iso_command_rejects_unsupported_format_before_nix_evaluation() {
        // No evaluator expectations: a panic here would prove Nix discovery
        // ran for an unsupported format.
        let ctx = AppContext::new(
            Arc::new(MockFakeEvaluator::new()),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_iso_builder(Arc::new(MockFakeIsoBuilderPort::new()));

        let err = execute(
            ctx,
            Path::new("."),
            Some("installer"),
            IsoOptions {
                target_format: "vmdk".to_string(),
            },
            false,
            &OutputOptions::human(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.body.kind,
            crate::application::contract::ErrorKind::Config
        );
        assert!(err.body.message.contains("unsupported iso format `vmdk`"));
        assert!(err.body.message.contains("supported: iso, raw-efi, qcow2"));
    }
}
