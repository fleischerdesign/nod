//! `config_export` use case (CFG-4a B13).

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use tokio::time::Instant;

use crate::config_layer::{ConfigLayerService, PROPOSE_TOTAL_TIMEOUT_SECS};
use crate::contract::ApiError;
use crate::use_cases::config_support::{discover_with_env, system_names};
use nod_domain::config_intent::{intent_set_digest, IntentId};
use nod_domain::config_workspace::{ExportReport, CFG4_REPORT_SCHEMA_VERSION};
use nod_domain::errors::NodError;

/// Request for `config_export`.
pub struct ExportRequest {
    /// Repository root.
    pub repo: PathBuf,
    /// Optional single system to render.
    pub system: Option<String>,
    /// Optional output file path.
    pub out: Option<PathBuf>,
    /// Overwrite an existing output file.
    pub force: bool,
    /// Optional intent id filter; empty renders all intents.
    pub intents: Vec<IntentId>,
}

fn path_under_nod(repo: &Path, path: &Path) -> bool {
    let first_normal = path.components().find_map(|component| match component {
        Component::CurDir => None,
        Component::Normal(name) => Some(name.to_string_lossy().to_string()),
        _ => Some(String::new()),
    });
    if path.is_relative() {
        return first_normal.as_deref() == Some("nod");
    }
    let repo_canonical = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let nod_dir = repo_canonical.join("nod");
    if path.starts_with(&nod_dir) || path.starts_with(repo.join("nod")) {
        return true;
    }
    if let Ok(relative) = path.strip_prefix(&repo_canonical) {
        return relative
            .components()
            .find_map(|component| match component {
                Component::CurDir => None,
                Component::Normal(name) => Some(name.to_string_lossy().to_string()),
                _ => Some(String::new()),
            })
            .as_deref()
            == Some("nod");
    }
    // Resolve the nearest existing ancestor to catch symlinked paths.
    if let Some(parent) = path.parent() {
        if let Ok(parent_canonical) = std::fs::canonicalize(parent) {
            if parent_canonical.starts_with(&nod_dir) {
                return true;
            }
        }
    }
    false
}

/// Executes `config_export`.
pub async fn execute(
    service: &ConfigLayerService,
    request: ExportRequest,
) -> Result<ExportReport, ApiError> {
    if let Some(out) = &request.out {
        if path_under_nod(&request.repo, out) {
            return Err(NodError::config_layer(
                "config.reserved_path",
                format!("refusing to export under nod/: {}", out.display()),
            )
            .into());
        }
    }
    let surface = service.select_surface(None)?;
    let deadline = Instant::now() + Duration::from_secs(PROPOSE_TOTAL_TIMEOUT_SECS);
    let source = service
        .source_fetch
        .working_tree_source(&request.repo)
        .await?;
    let full_set = service.read_intent_set(&source).await?;
    let intent_set = if request.intents.is_empty() {
        full_set
    } else {
        let mut filtered = nod_domain::config_intent::IntentSet::new();
        for id in &request.intents {
            let Some(document) = full_set.get(id) else {
                return Err(NodError::config_layer(
                    "config.intent_not_found",
                    format!("intent `{id}` does not exist"),
                )
                .into());
            };
            filtered.set_document(document.clone());
        }
        filtered
    };
    let systems = match &request.system {
        Some(system) => vec![system.clone()],
        None => {
            let (_env, discovered) =
                discover_with_env(service, &surface, &source, deadline).await?;
            system_names(&discovered)
        }
    };
    let rendered = surface.render_frozen(&intent_set, &systems);
    if rendered.is_empty() {
        return Err(NodError::config_layer(
            "config.repository_unsupported",
            "surface does not support frozen module rendering",
        )
        .into());
    }
    let (nix, redacted) = service.redaction_rules().redact_text(&rendered);
    let mut written_to: Option<String> = None;
    if let Some(out) = &request.out {
        if out.exists() && !request.force {
            return Err(ApiError::invalid_input(format!(
                "output file `{}` already exists; pass --force to overwrite",
                out.display()
            )));
        }
        std::fs::write(out, nix.as_bytes()).map_err(|error| {
            NodError::config_layer(
                "config.write_failed",
                format!("cannot write export to `{}`: {error}", out.display()),
            )
        })?;
        written_to = Some(out.display().to_string());
    }
    Ok(ExportReport {
        schema_version: CFG4_REPORT_SCHEMA_VERSION,
        systems,
        nix,
        redacted,
        intent_set_digest: intent_set_digest(&intent_set),
        out: written_to,
    })
}
