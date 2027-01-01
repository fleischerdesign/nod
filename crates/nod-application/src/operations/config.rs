//! `config_check` and `config_explain` operations (CFG-2, spec §17).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::OperationsContext;
use crate::use_cases::{check_config, explain_config};
use nod_domain::config_layer::{CheckDepth, CheckReport, ExplainReport, OptionPath};
use nod_domain::errors::NodError;
use nod_domain::time::now;

/// Input for `config_check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigCheckInput {
    /// Base revision; defaults to `HEAD`.
    #[serde(default)]
    pub base: Option<String>,
    /// Surface id; omitted selects the single registered adapter.
    #[serde(default)]
    pub surface: Option<String>,
    /// Optional system name filter (`--on`).
    #[serde(default)]
    pub system: Option<String>,
    /// Option paths to check (each an array of segments); default all changed.
    #[serde(default)]
    pub paths: Vec<Vec<String>>,
    /// Include bounded redacted raw evaluator output.
    #[serde(default)]
    pub raw: bool,
    /// Check depth (`interactive` default, `full` for CFG-3 proof levels 3/4).
    #[serde(default)]
    pub depth: CheckDepth,
}

/// Output for `config_check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigCheckOutput {
    /// The check report.
    pub report: CheckReport,
}

/// Input for `config_explain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigExplainInput {
    /// Exact option path segments (required).
    pub option: Vec<String>,
    /// Surface id; omitted selects the single registered adapter.
    #[serde(default)]
    pub surface: Option<String>,
    /// Optional system name filter (`--on`).
    #[serde(default)]
    pub system: Option<String>,
    /// Optional base revision for paired states.
    #[serde(default)]
    pub base: Option<String>,
    /// Include bounded redacted raw evaluator output.
    #[serde(default)]
    pub raw: bool,
}

/// Output for `config_explain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigExplainOutput {
    /// The explain report.
    pub report: ExplainReport,
}

fn feature_error() -> ApiError {
    ApiError::from(NodError::config_layer(
        "config.feature_disabled",
        "the configuration layer is disabled; set [config_layer] enabled = true in .nod.toml",
    ))
}

fn authorize_config(ctx: &OperationsContext, capability: &str) -> Result<(), ApiError> {
    let permit = ctx.authorize(capability, &[], now())?;
    if permit.requires_approval {
        return Err(ApiError::policy_approval_required(format!(
            "capability '{capability}' requires an approval, which CFG-2 read-only operations do not consume"
        )));
    }
    Ok(())
}

/// Runs `config_check`.
pub async fn config_check(
    ctx: &OperationsContext,
    input: ConfigCheckInput,
) -> Result<ConfigCheckOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    authorize_config(ctx, CapabilityId::ConfigCheck.as_str())?;
    let service = ctx.config_layer()?;
    let mut paths = Vec::with_capacity(input.paths.len());
    for segments in input.paths {
        let path = OptionPath::new(segments.clone())
            .map_err(|error| ApiError::from(error).with_details(json!({ "path": segments })))?;
        paths.push(path);
    }
    let report = check_config::execute(
        &service,
        check_config::CheckRequest {
            repo: ctx.flake_path().to_path_buf(),
            base: input.base,
            surface: input.surface,
            system: input.system,
            paths,
            raw: input.raw,
            depth: input.depth,
            base_source: None,
            scope_systems: None,
        },
    )
    .await?;
    Ok(ConfigCheckOutput { report })
}

/// Runs `config_explain`.
pub async fn config_explain(
    ctx: &OperationsContext,
    input: ConfigExplainInput,
) -> Result<ConfigExplainOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    authorize_config(ctx, CapabilityId::ConfigExplain.as_str())?;
    let service = ctx.config_layer()?;
    let option = OptionPath::new(input.option.clone())
        .map_err(|error| ApiError::from(error).with_details(json!({ "option": input.option })))?;
    let report = explain_config::execute(
        &service,
        explain_config::ExplainRequest {
            repo: ctx.flake_path().to_path_buf(),
            option,
            surface: input.surface,
            system: input.system,
            base: input.base,
            raw: input.raw,
        },
    )
    .await?;
    Ok(ConfigExplainOutput { report })
}
