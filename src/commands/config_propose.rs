//! `nod config set|add|override|retract|propose` (CFG-3, experimental off by
//! default).

use std::path::PathBuf;

use serde_json::Value;

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{
    config_commit, config_propose, ConfigCommitInput, ConfigProposeInput, ProposeChangeInput,
    ProposeOp,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::config::options::ConfigIntentArgs;
use crate::domain::config_intent::ProposeOutcome;
use crate::domain::errors::NodError;

/// Executes `nod config set|add|override` and returns the exit code.
pub async fn execute_intent(
    ctx: OperationsContext,
    op: ProposeOp,
    args: ConfigIntentArgs,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let value = match (args.value.as_deref(), args.str_value.as_deref()) {
        (Some(_), Some(_)) => {
            return Err(ApiError::invalid_input(
                "use either the JSON value positional or --str, not both",
            ))
        }
        (None, None) => {
            return Err(ApiError::invalid_input(
                "a value is required (JSON literal positional or --str)",
            ))
        }
        (Some(raw), None) => serde_json::from_str::<Value>(raw).map_err(|error| {
            ApiError::invalid_input(format!("value is not valid JSON: {error}"))
        })?,
        (None, Some(text)) => Value::String(text.to_string()),
    };
    validate_commit_flags(args.commit, args.branch.as_deref(), args.dry_run)?;
    let path = crate::commands::config_path::parse_option_path(&args.option)?;
    let mut systems = args.systems;
    systems.sort();
    systems.dedup();
    let input = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op,
            path: path.segments().to_vec(),
            value: Some(value),
            systems,
            id: args.id,
            order: args.order,
        }],
        reason: args.reason,
        dry_run: args.dry_run,
        surface: args.surface,
        undo: None,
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
        }],
        reason,
        dry_run,
        surface,
        undo: None,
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
        println!(
            "  {} {} {} systems=[{}] file={} action={:?} digest={}",
            change.id,
            change.op,
            change.path.display_dotted(),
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
