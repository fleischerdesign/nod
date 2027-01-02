//! `nod config set|add|override|retract|propose` (CFG-3, experimental off by
//! default).

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{
    config_commit, config_propose, ConfigCommitInput, ConfigProposeInput, ProposeChangeInput,
    ProposeOp,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::config::options::ConfigIntentArgs;
use crate::domain::config_intent::{ModuleKind, ModuleRef, ProposeOutcome, Selector};
use crate::domain::errors::NodError;

fn selector_from_flags(
    all: bool,
    tag: Option<&str>,
    role: Option<&str>,
) -> Result<Option<Selector>, ApiError> {
    if all && (tag.is_some() || role.is_some()) {
        return Err(ApiError::invalid_input(
            "--all cannot be combined with --tag or --role",
        ));
    }
    if !all && tag.is_none() && role.is_none() {
        return Ok(None);
    }
    if all {
        return Ok(Some(Selector::all()));
    }
    Ok(Some(match (tag, role) {
        (Some(tag), Some(role)) => Selector::tag_and_role(tag, role),
        (Some(tag), None) => Selector::tag(tag),
        (None, Some(role)) => Selector::role(role),
        (None, None) => unreachable!(),
    }))
}

fn scope_from_flags(
    systems: Vec<String>,
    all: bool,
    tag: Option<&str>,
    role: Option<&str>,
) -> Result<(Vec<String>, Option<Selector>), ApiError> {
    let selector = selector_from_flags(all, tag, role)?;
    let mut systems = systems;
    systems.sort();
    systems.dedup();
    if selector.is_some() && !systems.is_empty() {
        return Err(ApiError::invalid_input(
            "selector flags (--all/--tag/--role) are exclusive with --on",
        ));
    }
    if selector.is_none() && systems.is_empty() {
        return Err(ApiError::invalid_input(
            "one of --on, --all, --tag or --role is required",
        ));
    }
    Ok((systems, selector))
}

fn parse_package_attr(raw: &str) -> Result<Vec<String>, ApiError> {
    let path = crate::commands::config_path::parse_option_path(raw)?;
    let segments = path.segments().to_vec();
    nod_domain::config_intent::validate_package_attr(&segments)
        .map_err(|error| ApiError::from(error).with_details(json!({ "package": raw })))?;
    Ok(segments)
}

fn package_value_for_op(op: ProposeOp, packages: &[String]) -> Result<Value, ApiError> {
    let mut attrs = Vec::with_capacity(packages.len());
    for package in packages {
        attrs.push(parse_package_attr(package)?);
    }
    match op {
        ProposeOp::Add => Ok(json!({
            "kind": "package",
            "data": attrs.into_iter().map(|attr| json!({ "attr": attr })).collect::<Vec<_>>(),
        })),
        ProposeOp::Set | ProposeOp::Override => {
            if attrs.len() != 1 {
                return Err(ApiError::invalid_input(
                    "--package may be given once for set/override (use repeated --package for add)",
                ));
            }
            Ok(json!({ "kind": "package", "data": { "attr": attrs[0] } }))
        }
        ProposeOp::Retract | ProposeOp::ExcludeModule | ProposeOp::Remove | ProposeOp::Adopt => {
            Err(ApiError::invalid_input(
                "--package is only valid for set, add or override",
            ))
        }
    }
}

/// Executes `nod config set|add|override` and returns the exit code.
pub async fn execute_intent(
    ctx: OperationsContext,
    op: ProposeOp,
    args: ConfigIntentArgs,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let value = if !args.package.is_empty() {
        if args.value.is_some() || args.str_value.is_some() {
            return Err(ApiError::invalid_input(
                "--package cannot be combined with a JSON value or --str",
            ));
        }
        package_value_for_op(op, &args.package)?
    } else {
        match (args.value.as_deref(), args.str_value.as_deref()) {
            (Some(_), Some(_)) => {
                return Err(ApiError::invalid_input(
                    "use either the JSON value positional or --str, not both",
                ))
            }
            (None, None) => {
                return Err(ApiError::invalid_input(
                    "a value is required (JSON literal positional, --str or --package)",
                ))
            }
            (Some(raw), None) => serde_json::from_str::<Value>(raw).map_err(|error| {
                ApiError::invalid_input(format!("value is not valid JSON: {error}"))
            })?,
            (None, Some(text)) => Value::String(text.to_string()),
        }
    };
    validate_commit_flags(args.commit, args.branch.as_deref(), args.dry_run)?;
    let path = crate::commands::config_path::parse_option_path(&args.option)?;
    let (systems, selector) = scope_from_flags(
        args.systems,
        args.all,
        args.tag.as_deref(),
        args.role.as_deref(),
    )?;
    let input = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op,
            path: path.segments().to_vec(),
            value: Some(value),
            systems,
            id: args.id,
            order: args.order,
            selector,
            module: None,
            elements: None,
            keys: None,
            freeze: args.freeze,
            confirm_fallout: false,
        }],
        reason: args.reason,
        dry_run: args.dry_run,
        surface: args.surface,
        undo: None,
        refresh: Vec::new(),
        brings: args.brings,
        compare_alternatives: args.compare_alternatives,
    };
    run(ctx, input, args.commit, args.branch, output).await
}

fn validate_commit_flags(
    commit: bool,
    branch: Option<&str>,
    dry_run: bool,
) -> Result<(), ApiError> {
    if branch.is_some() && !commit {
        return Err(ApiError::invalid_input("--branch requires --commit"));
    }
    if commit && dry_run {
        return Err(ApiError::invalid_input(
            "--commit cannot be combined with --dry-run",
        ));
    }
    Ok(())
}

/// Executes `nod config adopt`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_adopt(
    ctx: OperationsContext,
    option: String,
    systems: Vec<String>,
    all: bool,
    tag: Option<String>,
    role: Option<String>,
    reason: String,
    dry_run: bool,
    surface: Option<String>,
    commit: bool,
    branch: Option<String>,
    brings: bool,
    compare_alternatives: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    validate_commit_flags(commit, branch.as_deref(), dry_run)?;
    let path = crate::commands::config_path::parse_option_path(&option)?;
    let (systems, selector) = scope_from_flags(systems, all, tag.as_deref(), role.as_deref())?;
    let input = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::Adopt,
            path: path.segments().to_vec(),
            value: None,
            systems,
            id: None,
            order: None,
            selector,
            module: None,
            elements: None,
            keys: None,
            freeze: false,
            confirm_fallout: false,
        }],
        reason,
        dry_run,
        surface,
        undo: None,
        refresh: Vec::new(),
        brings,
        compare_alternatives,
    };
    run(ctx, input, commit, branch, output).await
}

/// Executes `nod config exclude-module`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_exclude_module(
    ctx: OperationsContext,
    path: String,
    modules_path: bool,
    systems: Vec<String>,
    all: bool,
    tag: Option<String>,
    role: Option<String>,
    reason: String,
    confirm_fallout: bool,
    id: Option<String>,
    dry_run: bool,
    surface: Option<String>,
    commit: bool,
    branch: Option<String>,
    brings: bool,
    compare_alternatives: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    validate_commit_flags(commit, branch.as_deref(), dry_run)?;
    let (systems, selector) = scope_from_flags(systems, all, tag.as_deref(), role.as_deref())?;
    let module = ModuleRef {
        kind: if modules_path {
            ModuleKind::ModulesPath
        } else {
            ModuleKind::RepoPath
        },
        path,
    };
    module
        .validate()
        .map_err(|error| ApiError::from(error).with_details(json!({ "module": module })))?;
    let input = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::ExcludeModule,
            path: Vec::new(),
            value: None,
            systems,
            id,
            order: None,
            selector,
            module: Some(module),
            elements: None,
            keys: None,
            freeze: false,
            confirm_fallout,
        }],
        reason,
        dry_run,
        surface,
        undo: None,
        refresh: Vec::new(),
        brings,
        compare_alternatives,
    };
    run(ctx, input, commit, branch, output).await
}

/// Executes `nod config remove`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_remove(
    ctx: OperationsContext,
    option: String,
    values: Vec<String>,
    keys_mode: bool,
    systems: Vec<String>,
    all: bool,
    tag: Option<String>,
    role: Option<String>,
    freeze: bool,
    reason: String,
    id: Option<String>,
    dry_run: bool,
    surface: Option<String>,
    commit: bool,
    branch: Option<String>,
    brings: bool,
    compare_alternatives: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    validate_commit_flags(commit, branch.as_deref(), dry_run)?;
    if !freeze {
        return Err(ApiError::from(NodError::config_layer(
            "config.freeze_ack_required",
            "remove requires --freeze (snapshot remove acknowledgment)",
        )));
    }
    let path = crate::commands::config_path::parse_option_path(&option)?;
    let (systems, selector) = scope_from_flags(systems, all, tag.as_deref(), role.as_deref())?;
    let (elements, keys) = if keys_mode {
        let mut parsed_keys = Vec::with_capacity(values.len());
        for raw in values {
            let key = match serde_json::from_str::<Value>(&raw) {
                Ok(Value::String(text)) => text,
                Ok(_) => {
                    return Err(ApiError::invalid_input(
                        "--keys values must be strings (bare or JSON-quoted)",
                    ))
                }
                Err(_) => raw,
            };
            parsed_keys.push(key);
        }
        (None, Some(parsed_keys))
    } else {
        let mut parsed = Vec::with_capacity(values.len());
        for raw in values {
            parsed.push(serde_json::from_str::<Value>(&raw).map_err(|error| {
                ApiError::invalid_input(format!("remove value is not valid JSON: {error}"))
            })?);
        }
        (Some(parsed), None)
    };
    let input = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::Remove,
            path: path.segments().to_vec(),
            value: None,
            systems,
            id,
            order: None,
            selector,
            module: None,
            elements,
            keys,
            freeze: true,
            confirm_fallout: false,
        }],
        reason,
        dry_run,
        surface,
        undo: None,
        refresh: Vec::new(),
        brings,
        compare_alternatives,
    };
    run(ctx, input, commit, branch, output).await
}

/// Executes `nod config refresh`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_refresh(
    ctx: OperationsContext,
    ids: Vec<String>,
    reason: String,
    dry_run: bool,
    surface: Option<String>,
    brings: bool,
    compare_alternatives: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let input = ConfigProposeInput {
        changes: Vec::new(),
        reason,
        dry_run,
        surface,
        undo: None,
        refresh: ids,
        brings,
        compare_alternatives,
    };
    run(ctx, input, false, None, output).await
}

/// Executes `nod config retract`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_retract(
    ctx: OperationsContext,
    id: String,
    reason: String,
    dry_run: bool,
    surface: Option<String>,
    commit: bool,
    branch: Option<String>,
    brings: bool,
    compare_alternatives: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    validate_commit_flags(commit, branch.as_deref(), dry_run)?;
    let input = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::Retract,
            path: Vec::new(),
            value: None,
            systems: Vec::new(),
            id: Some(id),
            order: None,
            selector: None,
            module: None,
            elements: None,
            keys: None,
            freeze: false,
            confirm_fallout: false,
        }],
        reason,
        dry_run,
        surface,
        undo: None,
        refresh: Vec::new(),
        brings,
        compare_alternatives,
    };
    run(ctx, input, commit, branch, output).await
}

/// Executes `nod config propose --file`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_propose_file(
    ctx: OperationsContext,
    file: PathBuf,
    dry_run: bool,
    surface: Option<String>,
    commit: bool,
    branch: Option<String>,
    brings: bool,
    compare_alternatives: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let raw = std::fs::read_to_string(&file).map_err(|error| {
        ApiError::from(NodError::config(format!(
            "cannot read proposal file '{}': {error}",
            file.display()
        )))
    })?;
    let mut input: ConfigProposeInput = serde_json::from_str(&raw).map_err(|error| {
        ApiError::invalid_input(format!(
            "invalid proposal file '{}': {error}",
            file.display()
        ))
    })?;
    if dry_run {
        input.dry_run = true;
    }
    if surface.is_some() {
        input.surface = surface;
    }
    if brings {
        input.brings = true;
    }
    if compare_alternatives {
        input.compare_alternatives = true;
    }
    validate_commit_flags(commit, branch.as_deref(), input.dry_run)?;
    run(ctx, input, commit, branch, output).await
}

async fn run(
    ctx: OperationsContext,
    input: ConfigProposeInput,
    commit: bool,
    branch: Option<String>,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_propose(&ctx, input).await?;
    if commit && result.report.outcome == ProposeOutcome::Kept {
        let committed = config_commit(
            &ctx,
            ConfigCommitInput {
                proposal_digest: Some(result.report.proposal_digest.as_str().to_string()),
                branch,
                message: None,
                reprove: false,
                approval_id: None,
            },
        )
        .await?;
        if output.is_machine() {
            output.emit_success(CapabilityId::ConfigCommit.as_str(), &committed)?;
        } else {
            render_report(&result.report);
            crate::commands::config_lifecycle::render_commit(&committed.report);
        }
        return Ok(0);
    }
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigPropose.as_str(), &result)?;
    } else {
        render_report(&result.report);
    }
    Ok(match result.report.outcome {
        ProposeOutcome::Kept | ProposeOutcome::DryRun | ProposeOutcome::NoChange => 0,
        ProposeOutcome::Reverted => 1,
    })
}

fn escape_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                format!("\\u{{{:x}}}", character as u32)
            } else {
                character.to_string()
            }
        })
        .collect()
}

fn outcome_label(outcome: ProposeOutcome) -> &'static str {
    match outcome {
        ProposeOutcome::Kept => "kept",
        ProposeOutcome::DryRun => "dry_run",
        ProposeOutcome::Reverted => "reverted",
        ProposeOutcome::NoChange => "no_change",
    }
}

/// Renders a proposal report as human-readable text.
pub fn render_report(report: &crate::domain::config_intent::ProposeReport) {
    println!("outcome: {}", outcome_label(report.outcome));
    println!(
        "intent_set_digest: {} proposal_digest: {}",
        report.intent_set_digest, report.proposal_digest
    );
    println!(
        "loader: version={} digest={}",
        report.loader.version.as_deref().unwrap_or("-"),
        report.loader.digest.as_deref().unwrap_or("-")
    );
    println!(
        "gate: satisfied={} required=[{}] blocking=[{}]",
        report.gate.satisfied,
        report.gate.required.join(","),
        report
            .gate
            .blocking
            .iter()
            .map(|failure| format!("{}: {}", failure.code, escape_text(&failure.detail)))
            .collect::<Vec<_>>()
            .join("; ")
    );
    println!(
        "index: staged={} restored={}",
        report.index.staged, report.index.restored
    );
    for change in &report.changes {
        let target = change
            .path
            .as_ref()
            .map(|path| path.display_dotted())
            .or_else(|| {
                change
                    .module
                    .as_ref()
                    .map(|module| format!("{}:{}", module.kind.as_str(), module.path))
            })
            .unwrap_or_default();
        println!(
            "  {} {} {} systems=[{}] file={} action={:?} digest={}",
            change.id,
            change.op,
            target,
            change.systems.join(","),
            change.file,
            change.file_action,
            change.digest
        );
    }
    println!("preview: redacted={}", report.preview.redacted);
    print!("{}", report.preview.nix);
    if !report.preview.nix.ends_with('\n') {
        println!();
    }
    crate::commands::config_check::render_report(&report.check);
}
