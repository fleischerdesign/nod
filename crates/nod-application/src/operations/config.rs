//! `config_check` and `config_explain` operations (CFG-2, spec §17).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::OperationsContext;
use crate::use_cases::{check_config, explain_config, propose_config};
use nod_domain::config_intent::{
    derive_id, validate_document, IntentChange, IntentDocument, IntentId, IntentOp, IntentScope,
    IntentValue, ProposeReport, INTENT_SCHEMA_VERSION,
};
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
            "capability '{capability}' requires an approval, which CFG-3 config operations do not consume"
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

/// Operation selector for one proposal change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposeOp {
    /// Set a scalar/record value at priority 100.
    Set,
    /// Add list elements or attrs entries.
    Add,
    /// Override with mkForce at priority 50.
    Override,
    /// Retract an existing intent file by id.
    Retract,
}

/// One requested change in `config_propose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposeChangeInput {
    /// Operation to perform.
    pub op: ProposeOp,
    /// Option path segments (required for set/add/override).
    #[serde(default)]
    pub path: Vec<String>,
    /// Value object `{ "kind": "literal", "data": ... }` (required for set/add/override).
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Explicit sorted unique system scope (required for set/add/override).
    #[serde(default)]
    pub systems: Vec<String>,
    /// Optional explicit intent id (required for retract).
    #[serde(default)]
    pub id: Option<String>,
    /// Optional list add order (0..10000, add on lists only).
    #[serde(default)]
    pub order: Option<u32>,
}

/// Input for `config_propose` (strict; unknown fields are rejected).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigProposeInput {
    /// Requested changes in application order.
    pub changes: Vec<ProposeChangeInput>,
    /// Human reason for the change set (1..500 bytes).
    pub reason: String,
    /// Prove and restore instead of keeping the staged change.
    #[serde(default)]
    pub dry_run: bool,
    /// Surface id; omitted selects the single registered adapter.
    #[serde(default)]
    pub surface: Option<String>,
}

/// Output for `config_propose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigProposeOutput {
    /// The proposal report.
    pub report: ProposeReport,
}

fn proposal_input_error(detail: impl Into<String>) -> ApiError {
    ApiError::from(NodError::config_layer("config.intent_invalid", detail))
}

fn actor_label(ctx: &OperationsContext) -> String {
    let actor = ctx.actor();
    if let Some(agent) = actor
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return format!("agent:{agent}");
    }
    let user = actor.user.trim();
    if !user.is_empty() {
        format!("user:{user}")
    } else {
        format!("uid:{}", actor.uid)
    }
}

/// Runs `config_propose`.
pub async fn config_propose(
    ctx: &OperationsContext,
    input: ConfigProposeInput,
) -> Result<ConfigProposeOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    authorize_config(ctx, CapabilityId::ConfigPropose.as_str())?;
    let service = ctx.config_layer()?;
    let surface_id = service
        .select_surface(input.surface.as_deref())?
        .surface_id()
        .to_string();
    if input.reason.trim().is_empty() || input.reason.len() > 500 {
        return Err(proposal_input_error(
            "reason must be 1..500 bytes and not blank",
        ));
    }
    let actor = actor_label(ctx);
    let mut changes = Vec::with_capacity(input.changes.len());
    for change in input.changes {
        match change.op {
            ProposeOp::Retract => {
                if !change.path.is_empty()
                    || change.value.is_some()
                    || !change.systems.is_empty()
                    || change.order.is_some()
                {
                    return Err(proposal_input_error("retract accepts only the intent id"));
                }
                let raw_id = change
                    .id
                    .ok_or_else(|| proposal_input_error("retract requires an intent id"))?;
                changes.push(IntentChange::Retract(IntentId::parse(&raw_id)?));
            }
            ProposeOp::Set | ProposeOp::Add | ProposeOp::Override => {
                let op = match change.op {
                    ProposeOp::Set => IntentOp::Set,
                    ProposeOp::Add => IntentOp::Add,
                    ProposeOp::Override => IntentOp::Override,
                    ProposeOp::Retract => unreachable!(),
                };
                let path = OptionPath::new(change.path.clone())?;
                let raw_value = change
                    .value
                    .ok_or_else(|| proposal_input_error("value is required"))?;
                let value = IntentValue::from_proposal_value(&raw_value)?;
                let scope = IntentScope::new(change.systems);
                let id = match change.id {
                    Some(raw_id) => IntentId::parse(&raw_id)?,
                    None => derive_id(op, &path, &scope),
                };
                let document = IntentDocument {
                    schema_version: INTENT_SCHEMA_VERSION,
                    id,
                    surface: surface_id.clone(),
                    scope,
                    path,
                    op,
                    value,
                    reason: input.reason.clone(),
                    actor: actor.clone(),
                    order: change.order,
                    provenance: None,
                };
                validate_document(&document)?;
                changes.push(IntentChange::Upsert(document));
            }
        }
    }
    let report = propose_config::execute(
        &service,
        propose_config::ProposeRequest {
            repo: ctx.flake_path().to_path_buf(),
            changes,
            dry_run: input.dry_run,
            surface: input.surface,
        },
    )
    .await?;
    Ok(ConfigProposeOutput { report })
}
