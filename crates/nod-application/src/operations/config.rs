//! `config_check` and `config_explain` operations (CFG-2, spec §17).

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::{authorize_config_subject, OperationsContext};
use crate::use_cases::config_support::{
    collect_proposed_document_subject, collect_stored_document_subject, load_subject_intent_set,
    policy_subject_from_stored_documents, policy_subject_inventory, policy_subject_with_inventory,
    reject_config_approval, resolve_scope_subject_systems,
};
use crate::use_cases::{
    check_config, commit_config, explain_config, export_config, freeze_config, gate_config,
    handover_config, init_config,
    propose_config::{self, ProposeChange, RemoveChange},
};
use nod_domain::config_gate::GateReport;
use nod_domain::config_handover::{HandoverKind, HandoverReport};
use nod_domain::config_intent::{
    derive_id_v2, required_schema_version, validate_document, IntentDocument, IntentId, IntentOp,
    IntentScope, IntentValue, ModuleRef, ProposeReport, Selector, INTENT_SCHEMA_V2,
};
use nod_domain::config_layer::{CheckDepth, CheckReport, ExplainReport, OptionPath};
use nod_domain::config_workspace::{CommitReceipt, ExportReport, FreezeReport, InitReport};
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
    /// CFG-4d: include in-scope brings (requires `depth: full`).
    #[serde(default)]
    pub brings: bool,
    /// CFG-4d: opt-in alternative comparison (requires `brings`).
    #[serde(default)]
    pub compare_alternatives: bool,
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
    reject_config_approval(&permit, capability)
}

/// Authorizes a v2 subject for a config operation that consumes no approval.
fn authorize_config_subject_only(
    ctx: &OperationsContext,
    capability: &str,
    subject: &nod_domain::governance::ConfigPolicySubject,
) -> Result<(), ApiError> {
    let permit = authorize_config_subject(ctx, capability, subject)?;
    reject_config_approval(&permit, capability)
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
    if input.compare_alternatives && !input.brings {
        return Err(NodError::config_layer(
            "config.compare_requires_brings",
            "compare_alternatives requires brings",
        )
        .into());
    }
    if input.brings && input.depth != CheckDepth::Full {
        return Err(NodError::config_layer(
            "config.brings_requires_full",
            "brings requires check depth full",
        )
        .into());
    }
    let service = ctx.config_layer()?;
    let mut paths = Vec::with_capacity(input.paths.len());
    for segments in input.paths {
        let path = OptionPath::new(segments.clone())
            .map_err(|error| ApiError::from(error).with_details(json!({ "path": segments })))?;
        paths.push(path);
    }
    let inventory = if input.depth == CheckDepth::Full {
        crate::operations::discover_hosts(ctx).await.ok()
    } else {
        None
    };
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
            inventory,
            brings: input.brings,
            compare_alternatives: input.compare_alternatives,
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
    /// Exclude a module (CFG-4b, schema v2).
    ExcludeModule,
    /// Remove list elements or attrset keys from the base snapshot (CFG-4b C14).
    Remove,
    /// Adopt a hand-owned effective value as a set intent (CFG-4c E4).
    Adopt,
}

/// One requested change in `config_propose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposeChangeInput {
    /// Operation to perform.
    pub op: ProposeOp,
    /// Option path segments (required for set/add/override/remove).
    #[serde(default)]
    pub path: Vec<String>,
    /// Value object `{ "kind": "literal"|"package", "data": ... }` (set/add/override).
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// Explicit sorted unique system scope (exclusive with selector).
    #[serde(default)]
    pub systems: Vec<String>,
    /// Optional explicit intent id (required for retract).
    #[serde(default)]
    pub id: Option<String>,
    /// Optional list add order (0..10000, add on lists only).
    #[serde(default)]
    pub order: Option<u32>,
    /// Stored selector (`all`, `tag`, `role`, `tag`+`role`); exclusive with systems (C15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Selector>,
    /// Module reference for exclude-module (C9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<ModuleRef>,
    /// List elements to remove for remove (C14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<serde_json::Value>>,
    /// Attrset keys to remove for remove (C14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    /// Freeze acknowledgment for collection override (C12/C13) or remove (C14).
    #[serde(default)]
    pub freeze: bool,
    /// Confirm non-empty exclusion fallout (C11).
    #[serde(default)]
    pub confirm_fallout: bool,
}

/// Undo target for `config_propose` (B11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UndoInput {
    /// Commit revision to invert (exactly one parent, intent-only diff).
    pub commit: String,
}

/// Input for `config_propose` (strict; unknown fields are rejected).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigProposeInput {
    /// Requested changes in application order (exclusive with `undo`).
    #[serde(default)]
    pub changes: Vec<ProposeChangeInput>,
    /// Human reason for the change set (1..500 bytes).
    pub reason: String,
    /// Prove and restore instead of keeping the staged change.
    #[serde(default)]
    pub dry_run: bool,
    /// Surface id; omitted selects the single registered adapter.
    #[serde(default)]
    pub surface: Option<String>,
    /// CFG-4a: undo one intent commit instead of applying `changes`.
    #[serde(default)]
    pub undo: Option<UndoInput>,
    /// CFG-4b: refresh selector resolutions and remove snapshots (C18).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refresh: Vec<String>,
    /// CFG-4d: include in-scope brings in the proposal check.
    #[serde(default)]
    pub brings: bool,
    /// CFG-4d: opt-in alternative comparison (requires brings).
    #[serde(default)]
    pub compare_alternatives: bool,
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
    if !ctx.policy_uses_v2() {
        authorize_config(ctx, CapabilityId::ConfigPropose.as_str())?;
    }
    if input.compare_alternatives && !input.brings {
        return Err(NodError::config_layer(
            "config.compare_requires_brings",
            "compare_alternatives requires brings",
        )
        .into());
    }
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
    if input.undo.is_some() && !input.changes.is_empty() {
        return Err(proposal_input_error("undo is exclusive with changes"));
    }
    if !input.refresh.is_empty() && (!input.changes.is_empty() || input.undo.is_some()) {
        return Err(proposal_input_error(
            "refresh is exclusive with changes and undo",
        ));
    }
    if let Some(undo) = &input.undo {
        if undo.commit.trim().is_empty() || undo.commit.trim().starts_with('-') {
            return Err(proposal_input_error(
                "undo.commit must be a non-empty revision not starting with `-`",
            ));
        }
    }
    let refresh = input
        .refresh
        .iter()
        .map(|id| IntentId::parse(id))
        .collect::<Result<Vec<_>, _>>()?;
    let actor = actor_label(ctx);
    let mut changes = Vec::with_capacity(input.changes.len());
    let mut confirm_fallout = false;
    let mut needs_inventory = !refresh.is_empty();
    let mut explicit_selector = false;
    for change in input.changes {
        confirm_fallout |= change.confirm_fallout;
        let mut scope =
            |systems: Vec<String>, selector: Option<Selector>| -> Result<IntentScope, ApiError> {
                if selector.is_some() && !systems.is_empty() {
                    return Err(proposal_input_error(
                        "selector is exclusive with explicit systems",
                    ));
                }
                if selector.is_none() && systems.is_empty() {
                    return Err(proposal_input_error("systems or selector is required"));
                }
                if let Some(selector_value) = &selector {
                    nod_domain::config_intent::validate_selector(selector_value)?;
                    needs_inventory = true;
                    explicit_selector = true;
                }
                Ok(match selector {
                    Some(selector_value) => IntentScope {
                        systems,
                        selector: Some(selector_value),
                    },
                    None => IntentScope::new(systems),
                })
            };
        match change.op {
            ProposeOp::Retract => {
                if !change.path.is_empty()
                    || change.value.is_some()
                    || !change.systems.is_empty()
                    || change.order.is_some()
                    || change.selector.is_some()
                    || change.module.is_some()
                    || change.elements.is_some()
                    || change.keys.is_some()
                    || change.freeze
                {
                    return Err(proposal_input_error("retract accepts only the intent id"));
                }
                let raw_id = change
                    .id
                    .ok_or_else(|| proposal_input_error("retract requires an intent id"))?;
                changes.push(ProposeChange::Retract(IntentId::parse(&raw_id)?));
            }
            ProposeOp::ExcludeModule => {
                if change.freeze {
                    return Err(proposal_input_error("exclude-module forbids freeze"));
                }
                if !change.path.is_empty()
                    || change.value.is_some()
                    || change.order.is_some()
                    || change.elements.is_some()
                    || change.keys.is_some()
                {
                    return Err(proposal_input_error(
                        "exclude-module accepts only module and scope",
                    ));
                }
                let module = change
                    .module
                    .ok_or_else(|| proposal_input_error("exclude-module requires module"))?;
                module.validate()?;
                let scope = scope(change.systems, change.selector)?;
                let id = match change.id {
                    Some(raw_id) => IntentId::parse(&raw_id)?,
                    None => derive_id_v2(IntentOp::ExcludeModule, None, Some(&module), &scope),
                };
                let document = IntentDocument {
                    schema_version: INTENT_SCHEMA_V2,
                    id,
                    surface: surface_id.clone(),
                    scope,
                    path: None,
                    op: IntentOp::ExcludeModule,
                    value: None,
                    reason: input.reason.clone(),
                    actor: actor.clone(),
                    order: None,
                    provenance: None,
                    module: Some(module),
                    freeze: None,
                };
                if document.scope.selector.is_none() {
                    validate_document(&document)?;
                }
                changes.push(ProposeChange::Upsert {
                    document,
                    freeze_ack: false,
                });
            }
            ProposeOp::Remove => {
                if !change.freeze {
                    return Err(NodError::config_layer(
                        "config.freeze_ack_required",
                        "remove requires freeze acknowledgment (--freeze)",
                    )
                    .into());
                }
                if change.value.is_some() || change.order.is_some() || change.module.is_some() {
                    return Err(proposal_input_error(
                        "remove accepts path, elements or keys, scope and freeze",
                    ));
                }
                if change.elements.is_some() == change.keys.is_some() {
                    return Err(proposal_input_error(
                        "remove requires exactly one of elements or keys",
                    ));
                }
                let path = OptionPath::new(change.path.clone())?;
                let scope = scope(change.systems, change.selector)?;
                let id = change.id.as_deref().map(IntentId::parse).transpose()?;
                changes.push(ProposeChange::Remove(RemoveChange {
                    path,
                    scope,
                    elements: change.elements,
                    keys: change.keys,
                    id,
                }));
            }
            ProposeOp::Adopt => {
                if change.value.is_some()
                    || change.order.is_some()
                    || change.module.is_some()
                    || change.elements.is_some()
                    || change.keys.is_some()
                    || change.freeze
                    || change.id.is_some()
                {
                    return Err(proposal_input_error("adopt accepts only path and scope"));
                }
                let path = OptionPath::new(change.path.clone())?;
                let scope = scope(change.systems, change.selector)?;
                changes.push(ProposeChange::Adopt { path, scope });
            }
            ProposeOp::Set | ProposeOp::Add | ProposeOp::Override => {
                if change.module.is_some() || change.elements.is_some() || change.keys.is_some() {
                    return Err(proposal_input_error(
                        "module, elements and keys are not valid for set/add/override",
                    ));
                }
                let op = match change.op {
                    ProposeOp::Set => IntentOp::Set,
                    ProposeOp::Add => IntentOp::Add,
                    ProposeOp::Override => IntentOp::Override,
                    ProposeOp::Retract
                    | ProposeOp::ExcludeModule
                    | ProposeOp::Remove
                    | ProposeOp::Adopt => unreachable!(),
                };
                let path = OptionPath::new(change.path.clone())?;
                let raw_value = change
                    .value
                    .ok_or_else(|| proposal_input_error("value is required"))?;
                let value = IntentValue::from_proposal_value(&raw_value)?;
                let scope = scope(change.systems, change.selector)?;
                let id = match change.id {
                    Some(raw_id) => IntentId::parse(&raw_id)?,
                    None => derive_id_v2(op, Some(&path), None, &scope),
                };
                let mut document = IntentDocument {
                    schema_version: INTENT_SCHEMA_V2,
                    id,
                    surface: surface_id.clone(),
                    scope,
                    path: Some(path),
                    op,
                    value: Some(value),
                    reason: input.reason.clone(),
                    actor: actor.clone(),
                    order: change.order,
                    provenance: None,
                    module: None,
                    freeze: None,
                };
                document.schema_version = required_schema_version(&document);
                if document.scope.selector.is_none() {
                    validate_document(&document)?;
                }
                changes.push(ProposeChange::Upsert {
                    document,
                    freeze_ack: change.freeze,
                });
            }
        }
    }
    let mut inventory = if needs_inventory {
        match crate::operations::discover_hosts(ctx).await {
            Ok(hosts) => Some(hosts),
            Err(error) if explicit_selector => return Err(error),
            Err(_) => None,
        }
    } else {
        None
    };
    if ctx.policy_uses_v2() {
        if inventory.is_none() {
            inventory = Some(policy_subject_inventory(ctx).await?);
        }
        let inventory_ref = inventory.as_deref().unwrap_or(&[]);
        let mut systems = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let needs_current = changes
            .iter()
            .any(|change| matches!(change, ProposeChange::Retract(_)))
            || !refresh.is_empty()
            || input.undo.is_some();
        let current_set = if needs_current {
            Some(load_subject_intent_set(&service, ctx.flake_path()).await?)
        } else {
            None
        };
        for change in &changes {
            match change {
                ProposeChange::Upsert { document, .. } => collect_proposed_document_subject(
                    document,
                    Some(inventory_ref),
                    &mut systems,
                    &mut paths,
                )?,
                ProposeChange::Remove(spec) => {
                    resolve_scope_subject_systems(&spec.scope, Some(inventory_ref), &mut systems)?;
                    paths.insert(spec.path.clone());
                }
                ProposeChange::Adopt { path, scope } => {
                    resolve_scope_subject_systems(scope, Some(inventory_ref), &mut systems)?;
                    paths.insert(path.clone());
                }
                ProposeChange::Retract(id) => {
                    if let Some(document) = current_set.as_ref().and_then(|set| set.get(id)) {
                        collect_stored_document_subject(document, &mut systems, &mut paths);
                    }
                }
            }
        }
        for id in &refresh {
            if let Some(document) = current_set.as_ref().and_then(|set| set.get(id)) {
                collect_stored_document_subject(document, &mut systems, &mut paths);
            }
        }
        if let Some(undo) = &input.undo {
            let repo_port = service.intent_repo().ok_or_else(|| {
                ApiError::from(NodError::config_layer(
                    "config.policy_subject_unavailable",
                    "no intent repository adapter is bound for undo subject derivation",
                ))
            })?;
            let diff = repo_port
                .commit_intent_diff(ctx.flake_path(), &undo.commit)
                .await
                .map_err(|error| {
                    ApiError::from(NodError::config_layer(
                        "config.policy_subject_unavailable",
                        format!("cannot read undo commit intents: {error}"),
                    ))
                })?;
            let delta = nod_domain::config_intent::intent_set_delta(&diff.before, &diff.after);
            systems.extend(delta.systems);
            paths.extend(delta.paths);
        }
        let subject = policy_subject_with_inventory(&surface_id, systems, paths, inventory_ref)?;
        authorize_config_subject_only(ctx, CapabilityId::ConfigPropose.as_str(), &subject)?;
    }
    let report = propose_config::execute(
        &service,
        propose_config::ProposeRequest {
            repo: ctx.flake_path().to_path_buf(),
            changes,
            dry_run: input.dry_run,
            surface: input.surface,
            undo: input.undo.as_ref().map(|undo| undo.commit.clone()),
            reason: input.reason,
            actor,
            refresh,
            inventory,
            confirm_fallout,
            brings: input.brings,
            compare_alternatives: input.compare_alternatives,
        },
    )
    .await?;
    Ok(ConfigProposeOutput { report })
}

/// Input for `config_init`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigInitInput {
    /// Read-only verify mode: report coverage and inert proof (B6).
    #[serde(default)]
    pub verify: bool,
    /// Base revision for `--verify` (defaults to HEAD).
    #[serde(default)]
    pub base: Option<String>,
    /// Prove and restore instead of keeping the scaffold.
    #[serde(default)]
    pub dry_run: bool,
    /// Upgrade canonical loader v1 to v2 (CFG-4b C7).
    #[serde(default)]
    pub upgrade: bool,
}

/// Output for `config_init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigInitOutput {
    /// The init/verify report.
    pub report: InitReport,
}

/// Input for `config_commit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigCommitInput {
    /// Proposal digest to commit; omitted uses the latest evidence record.
    #[serde(default)]
    pub proposal_digest: Option<String>,
    /// Target branch: omitted commits to the current branch; an empty string
    /// creates `nod/<12 hex digest>`; a name creates that branch selectively.
    #[serde(default)]
    pub branch: Option<String>,
    /// Commit subject (1..72 characters); default describes the operation.
    #[serde(default)]
    pub message: Option<String>,
    /// Re-prove the working tree when no evidence record exists.
    #[serde(default)]
    pub reprove: bool,
    /// Approval id bound to the proposal digest (required by a
    /// `require_approval` rule for `config_commit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
}

/// Output for `config_commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigCommitOutput {
    /// The commit receipt/report.
    pub report: CommitReceipt,
}

/// Input for `config_freeze`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigFreezeInput {
    /// Human reason (1..500 bytes).
    pub reason: String,
    /// Prove and restore instead of keeping the frozen module.
    #[serde(default)]
    pub dry_run: bool,
}

/// Output for `config_freeze`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigFreezeOutput {
    /// The freeze report.
    pub report: FreezeReport,
}

/// Input for `config_export`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigExportInput {
    /// Optional single system to render.
    #[serde(default)]
    pub system: Option<String>,
    /// Optional output path (refused under `nod/`; existing files need `force`).
    #[serde(default)]
    pub out: Option<String>,
    /// Overwrite an existing output file.
    #[serde(default)]
    pub force: bool,
    /// Optional intent id filter (`--intent`); empty renders the full set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intents: Vec<String>,
}

/// Output for `config_export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigExportOutput {
    /// The export report (rendered Nix text and metadata).
    pub report: ExportReport,
}

/// Runs `config_init` (`--verify` is read-only).
pub async fn config_init(
    ctx: &OperationsContext,
    input: ConfigInitInput,
) -> Result<ConfigInitOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    authorize_config(ctx, CapabilityId::ConfigInit.as_str())?;
    if input.verify && input.upgrade {
        return Err(proposal_input_error(
            "verify and upgrade are mutually exclusive",
        ));
    }
    let service = ctx.config_layer()?;
    let report = init_config::execute(
        &service,
        init_config::InitRequest {
            repo: ctx.flake_path().to_path_buf(),
            verify: input.verify,
            base: input.base,
            dry_run: input.dry_run,
            upgrade: input.upgrade,
        },
    )
    .await?;
    Ok(ConfigInitOutput { report })
}

/// Runs `config_commit`.
pub async fn config_commit(
    ctx: &OperationsContext,
    input: ConfigCommitInput,
) -> Result<ConfigCommitOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    if !ctx.policy_uses_v2() {
        // Step 1 v1-style authorization stays before any commit lookup/write.
        let permit = ctx.authorize(CapabilityId::ConfigCommit.as_str(), &[], now())?;
        if permit.requires_approval
            && input.approval_id.is_none()
            && ctx.approval_assertion().is_none()
        {
            return Err(ApiError::policy_approval_required(format!(
                "capability '{}' requires an approval",
                CapabilityId::ConfigCommit.as_str()
            ))
            .with_hint(commit_config::commit_approval_hint()));
        }
    }
    let service = ctx.config_layer()?;
    let report = commit_config::execute_with_context(
        &service,
        commit_config::CommitRequest {
            repo: ctx.flake_path().to_path_buf(),
            proposal_digest: input.proposal_digest,
            branch: input.branch,
            message: input.message,
            reprove: input.reprove,
            actor: actor_label(ctx),
            approval_id: input.approval_id,
        },
        ctx,
    )
    .await?;
    Ok(ConfigCommitOutput { report })
}

/// Runs `config_freeze`.
pub async fn config_freeze(
    ctx: &OperationsContext,
    input: ConfigFreezeInput,
) -> Result<ConfigFreezeOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    if !ctx.policy_uses_v2() {
        authorize_config(ctx, CapabilityId::ConfigFreeze.as_str())?;
    }
    if input.reason.trim().is_empty() || input.reason.len() > 500 {
        return Err(proposal_input_error(
            "reason must be 1..500 bytes and not blank",
        ));
    }
    let service = ctx.config_layer()?;
    if ctx.policy_uses_v2() {
        let surface_id = service.select_surface(None)?.surface_id().to_string();
        let intent_set = load_subject_intent_set(&service, ctx.flake_path()).await?;
        let inventory = policy_subject_inventory(ctx).await?;
        let subject = policy_subject_from_stored_documents(
            &surface_id,
            intent_set.iter().map(|(_, document)| document),
            &inventory,
        )?;
        authorize_config_subject_only(ctx, CapabilityId::ConfigFreeze.as_str(), &subject)?;
    }
    let report = freeze_config::execute(
        &service,
        freeze_config::FreezeRequest {
            repo: ctx.flake_path().to_path_buf(),
            reason: input.reason,
            dry_run: input.dry_run,
        },
    )
    .await?;
    Ok(ConfigFreezeOutput { report })
}

/// Runs `config_export`.
pub async fn config_export(
    ctx: &OperationsContext,
    input: ConfigExportInput,
) -> Result<ConfigExportOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    authorize_config(ctx, CapabilityId::ConfigExport.as_str())?;
    let service = ctx.config_layer()?;
    if let Some(system) = &input.system {
        if system.trim().is_empty() {
            return Err(proposal_input_error("system must be a non-empty name"));
        }
    }
    let intents = input
        .intents
        .iter()
        .map(|id| IntentId::parse(id))
        .collect::<Result<Vec<_>, _>>()?;
    let report = export_config::execute(
        &service,
        export_config::ExportRequest {
            repo: ctx.flake_path().to_path_buf(),
            system: input.system,
            out: input.out.map(std::path::PathBuf::from),
            force: input.force,
            intents,
        },
    )
    .await?;
    Ok(ConfigExportOutput { report })
}

/// Input for `config_gate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigGateInput {
    /// Base revision (must be an ancestor of the revision).
    pub base: String,
    /// Revision to prove; defaults to `HEAD`.
    #[serde(default)]
    pub revision: Option<String>,
    /// Systems whose cross-system references are accepted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept_cross_system: Vec<String>,
    /// Accept drift findings on the revision.
    #[serde(default)]
    pub accept_drift: bool,
}

/// Output for `config_gate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigGateOutput {
    /// The gate report.
    pub report: GateReport,
}

/// Runs `config_gate`.
pub async fn config_gate(
    ctx: &OperationsContext,
    input: ConfigGateInput,
) -> Result<ConfigGateOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    authorize_config(ctx, CapabilityId::ConfigGate.as_str())?;
    if input.base.trim().is_empty() || input.base.trim().starts_with('-') {
        return Err(NodError::config_layer(
            "config.gate_base_invalid",
            "base must be a non-empty revision not starting with `-`",
        )
        .into());
    }
    if let Some(revision) = input.revision.as_deref() {
        if revision.trim().is_empty() || revision.trim().starts_with('-') {
            return Err(NodError::config_layer(
                "config.gate_base_invalid",
                "revision must be a non-empty revision not starting with `-`",
            )
            .into());
        }
    }
    let service = ctx.config_layer()?;
    let inventory = crate::operations::discover_hosts(ctx).await.ok();
    let report = gate_config::execute(
        &service,
        gate_config::GateRequest {
            repo: ctx.flake_path().to_path_buf(),
            base: input.base,
            revision: input.revision,
            accept_cross_system: input.accept_cross_system,
            accept_drift: input.accept_drift,
            actor: actor_label(ctx),
            inventory,
        },
    )
    .await?;
    Ok(ConfigGateOutput { report })
}

/// Input for `config_handover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigHandoverInput {
    /// `release` or `detach`.
    pub kind: HandoverKind,
    /// Named intent ids.
    pub intents: Vec<String>,
    /// Exact unified patch text (required for release, optional for detach).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    /// Human reason (1..500 bytes).
    pub reason: String,
    /// Prove and restore instead of keeping the staged change.
    #[serde(default)]
    pub dry_run: bool,
    /// Commit the kept handover in the same operation.
    #[serde(default)]
    pub commit: bool,
}

/// Output for `config_handover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigHandoverOutput {
    /// The handover report.
    pub report: HandoverReport,
    /// Commit receipt when `commit` was requested and the handover was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitReceipt>,
}

/// Runs `config_handover`.
pub async fn config_handover(
    ctx: &OperationsContext,
    input: ConfigHandoverInput,
) -> Result<ConfigHandoverOutput, ApiError> {
    if !ctx.features().config_layer_enabled() {
        return Err(feature_error());
    }
    if !ctx.policy_uses_v2() {
        authorize_config(ctx, CapabilityId::ConfigHandover.as_str())?;
    }
    if input.reason.trim().is_empty() || input.reason.len() > 500 {
        return Err(proposal_input_error(
            "reason must be 1..500 bytes and not blank",
        ));
    }
    if input.intents.is_empty() {
        return Err(proposal_input_error("at least one intent id is required"));
    }
    if input.commit && input.dry_run {
        return Err(proposal_input_error(
            "--commit cannot be combined with --dry-run",
        ));
    }
    if input.kind == HandoverKind::Release && input.patch.is_none() {
        return Err(NodError::config_layer(
            "config.patch_invalid",
            "release requires a verified patch",
        )
        .into());
    }
    let intents = input
        .intents
        .iter()
        .map(|id| IntentId::parse(id))
        .collect::<Result<Vec<_>, _>>()?;
    let service = ctx.config_layer()?;
    if ctx.policy_uses_v2() {
        let surface_id = service.select_surface(None)?.surface_id().to_string();
        let intent_set = load_subject_intent_set(&service, ctx.flake_path()).await?;
        let unique: BTreeSet<IntentId> = intents.iter().cloned().collect();
        let inventory = policy_subject_inventory(ctx).await?;
        let subject = policy_subject_from_stored_documents(
            &surface_id,
            unique.iter().filter_map(|id| intent_set.get(id)),
            &inventory,
        )?;
        authorize_config_subject_only(ctx, CapabilityId::ConfigHandover.as_str(), &subject)?;
    }
    let actor = actor_label(ctx);
    let report = handover_config::execute(
        &service,
        handover_config::HandoverRequest {
            repo: ctx.flake_path().to_path_buf(),
            kind: input.kind,
            intents,
            patch: input.patch.map(|text| text.into_bytes()),
            reason: input.reason,
            dry_run: input.dry_run,
            actor,
        },
    )
    .await?;
    let mut commit_receipt = None;
    if input.commit && report.outcome == nod_domain::config_intent::ProposeOutcome::Kept {
        let committed = config_commit(
            ctx,
            ConfigCommitInput {
                proposal_digest: report.proposal_digest.clone(),
                branch: None,
                message: None,
                reprove: false,
                approval_id: None,
            },
        )
        .await?;
        commit_receipt = Some(committed.report);
    }
    Ok(ConfigHandoverOutput {
        report,
        commit: commit_receipt,
    })
}
