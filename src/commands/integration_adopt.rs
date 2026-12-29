//! `nod integration adopt`: take ownership of resources that already match the
//! declaration (ADR-032).
//!
//! The integration is resolved exactly like `nod integration plan`: a
//! declaration or an ad-hoc `--command`. Nothing is inferred; `--apply` writes
//! the marker, and a conflicting resource needs `--force <id>`.

use std::path::Path;
use std::time::Duration;

use crate::application::contract::ApiError;
use crate::application::use_cases::adopt::{self, AdoptOptions};
use crate::commands::output::OutputOptions;
use crate::domain::errors::NodError;
use crate::infrastructure::config::toml_config::TomlConfigStore;
use crate::infrastructure::provider::process::ProcessProviderFactory;
use crate::infrastructure::state::integration_lock::IntegrationLock;
use crate::infrastructure::storage::integration_ownership::IntegrationOwnershipStore;

/// Runs one adoption pass and renders the report.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    integration: Option<&str>,
    state_dir: &Path,
    command: Option<&Path>,
    settings_path: Option<&Path>,
    desired_path: Option<&Path>,
    force: &[String],
    apply: bool,
    env: &[String],
    output: &OutputOptions,
    flake: &str,
    config: Option<&Path>,
) -> Result<(), ApiError> {
    let store = match config {
        Some(path) => TomlConfigStore::from_file(path)?,
        None => TomlConfigStore::new(Path::new(flake))?,
    };

    let fleet = match integration {
        Some(_) => {
            Some(crate::infrastructure::config::fleet::load(Path::new(flake), &store).await?)
        }
        None => None,
    };
    let configured = match integration {
        Some(name) => Some(
            fleet
                .as_ref()
                .and_then(|fleet| fleet.integrations.get(name))
                .ok_or_else(|| {
                    NodError::config(format!(
                        "integration `{name}` is not declared in the fleet declaration"
                    ))
                })?,
        ),
        None => None,
    };

    let command_path = command
        .or_else(|| configured.map(|entry| entry.command.as_path()))
        .ok_or_else(|| {
            NodError::config("pass an integration name declared in the config, or --command <path>")
        })?;

    let settings = match settings_path {
        Some(path) => read_json(path)?,
        None => configured
            .and_then(|entry| entry.settings.clone())
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
    };

    let desired = match desired_path {
        Some(path) => {
            let raw = std::fs::read_to_string(path).map_err(|error| {
                NodError::config(format!(
                    "cannot read desired state {}: {error}",
                    path.display()
                ))
            })?;
            crate::application::use_cases::reconcile::parse_desired(&raw)?
        }
        None => {
            let source = configured
                .and_then(|entry| entry.desired.as_ref())
                .ok_or_else(|| {
                    NodError::config("pass --desired or declare `desired` for the integration")
                })?;
            crate::infrastructure::config::fleet::resolve_desired(source)?
        }
    };

    let environment = {
        let mut names = configured
            .map(|entry| entry.env.clone())
            .unwrap_or_default();
        for name in env {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    };
    let env_files = configured
        .map(|entry| entry.env_files.clone())
        .unwrap_or_default();
    let timeout = Duration::from_secs(
        configured
            .and_then(|entry| entry.timeout_secs)
            .unwrap_or(60),
    );

    // A reconcile may run while an operator adopts; the lock keeps the two from
    // rewriting the ownership record from different snapshots. An ad-hoc
    // `--command` has no configured name to lock on, and is documented as such.
    let _lock = match integration {
        Some(name) => Some(IntegrationLock::acquire(state_dir, name)?),
        None => None,
    };

    let provider_factory = ProcessProviderFactory::new();
    let mut report = adopt::execute_with_env_files(
        &provider_factory,
        command_path,
        &settings,
        &desired.resources,
        AdoptOptions {
            apply,
            force: force.to_vec(),
        },
        &environment,
        &env_files,
        timeout,
    )
    .await?;
    let integration_name = integration
        .map(str::to_string)
        .unwrap_or_else(|| report.integration.clone());
    report.integration = integration_name.clone();

    // Adoption is evidence: the marker (where the kind has one) and the record.
    // A corrupt record is a hard error — overwriting it would lose what the
    // daemon recorded.
    if apply && !report.adopted_resources.is_empty() {
        let store = IntegrationOwnershipStore::new(state_dir);
        let mut record = store.load(&integration_name)?.unwrap_or_default();
        record.integration = integration_name.clone();
        for (kind, id) in &report.adopted_resources {
            record.adopt(kind, id);
        }
        store.save(&record)?;
    }

    let outcome = if !report.failed.is_empty() {
        "failed"
    } else if report.adopted > 0 {
        "adopted"
    } else if !report.conflicts.is_empty() {
        "conflict"
    } else if report.eligible > 0 {
        "planned"
    } else {
        "unchanged"
    };
    // The audit is part of the run, not of the output format.
    {
        use crate::domain::ports::audit_store::AuditStorePort;
        let store = crate::infrastructure::state::DaemonAuditStore::new(
            std::sync::Arc::new(crate::infrastructure::control::DaemonClient::from_env()),
            crate::domain::control::ResolvedDaemonTarget::Local {
                socket: crate::infrastructure::control::local_daemon_socket(),
            },
            Some(std::sync::Arc::new(
                crate::infrastructure::state::LocalAuditStore::new(state_dir),
            )),
            Some(state_dir.join("private").join("audit.jsonl")),
        );
        let entry = crate::domain::audit::AuditEntry::new(
            &integration_name,
            crate::domain::audit::AuditOperation::provider(),
            outcome,
        )
        .with_actor(Some(crate::infrastructure::identity::current_actor()));
        if let Err(error) = store.record(entry).await {
            tracing::warn!(integration = %integration_name, %error, "cannot record the integration run in the audit trail");
        }
    }

    if output.is_machine() {
        let value = serde_json::json!({
            "integration": report.integration,
            "version": report.version,
            "observed": report.observed,
            "unowned": report.unowned,
            "eligible": report.eligible,
            "conflicts": report
                .conflicts
                .iter()
                .map(|(id, differences)| serde_json::json!({
                    "id": id,
                    "differences": differences,
                }))
                .collect::<Vec<_>>(),
            "skipped": report.skipped,
            "adopted": report.adopted,
            "failed": report.failed,
        });
        if apply && !report.failed.is_empty() {
            let error: ApiError =
                NodError::provider(format!("{} resource(s) failed", report.failed.len())).into();
            return Err(error.with_details(value));
        }
        output.emit_success(
            crate::application::catalog::cli_ops::INTEGRATION_ADOPT,
            &value,
        )?;
        return Ok(());
    }

    println!("integration {} {}", report.integration, report.version);
    println!("observed  {}", report.observed);
    println!("unowned   {}", report.unowned);
    println!("eligible  {}", report.eligible);
    println!("conflicts {}", report.conflicts.len());
    for (id, differences) in &report.conflicts {
        println!("          {id}: {}", differences.join("; "));
    }
    println!("skipped   {}", report.skipped);
    println!("adopted   {}", report.adopted);
    println!("failed    {}", report.failed.len());
    for reason in &report.failed {
        println!("          {reason}");
    }

    if !apply {
        println!("\ndry run: pass --apply to stamp the marker on the eligible resources");
    }
    if apply && !report.failed.is_empty() {
        return Err(
            NodError::provider(format!("{} resource(s) failed", report.failed.len())).into(),
        );
    }
    Ok(())
}

/// Reads a JSON file, naming the path on failure.
fn read_json(path: &Path) -> Result<serde_json::Value, NodError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| NodError::config(format!("cannot read {}: {error}", path.display())))?;
    serde_json::from_str(&raw)
        .map_err(|error| NodError::config(format!("cannot parse {}: {error}", path.display())))
}
