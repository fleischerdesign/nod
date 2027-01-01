//! `nod config check` (CFG-2, experimental off-by-default surface).

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{config_check, ConfigCheckInput};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::config_layer::{
    CheckReport, CheckStatus, ConfigPath, Definition, DerivedState, PathChange, ProofLevels,
    ProofReason, ProofResult, SourceSummary, SystemCheckReport, ValueRepr,
};

/// Runs `config_check`, prints the report and returns the check exit code
/// override (0 for proven/no_changes, 1 for failed/unprovable/not_evaluated).
pub async fn execute(
    ctx: OperationsContext,
    input: ConfigCheckInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_check(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigCheck.as_str(), &result)?;
    } else {
        render_report(&result.report);
    }
    if !result.report.drift.is_empty() {
        return Ok(1);
    }
    Ok(match result.report.status {
        CheckStatus::Proven | CheckStatus::NoChanges => 0,
        CheckStatus::Failed | CheckStatus::Unprovable | CheckStatus::NotEvaluated => 1,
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

fn format_value(value: &ValueRepr) -> String {
    match value {
        ValueRepr::Json { value } => {
            let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
            if text.chars().count() > 160 {
                let truncated: String = text.chars().take(157).collect();
                format!("{truncated}...")
            } else {
                text
            }
        }
        ValueRepr::Unserializable { reason } => format!(
            "<unserializable{}>",
            reason
                .as_ref()
                .map(|value| format!(": {}", escape_text(value)))
                .unwrap_or_default()
        ),
        ValueRepr::Function { reason } => format!(
            "<function{}>",
            reason
                .as_ref()
                .map(|value| format!(": {}", escape_text(value)))
                .unwrap_or_default()
        ),
        ValueRepr::DerivationWithoutName { reason } => format!(
            "<derivation_without_name{}>",
            reason
                .as_ref()
                .map(|value| format!(": {}", escape_text(value)))
                .unwrap_or_default()
        ),
        ValueRepr::Unavailable { reason } => format!(
            "<unavailable{}>",
            reason
                .as_ref()
                .map(|value| format!(": {}", escape_text(value)))
                .unwrap_or_default()
        ),
        ValueRepr::Redacted { reason } => format!(
            "<redacted{}>",
            reason
                .as_ref()
                .map(|value| format!(": {}", escape_text(value)))
                .unwrap_or_default()
        ),
    }
}

fn format_reason(reason: &ProofReason) -> String {
    match &reason.detail {
        Some(detail) => format!("{} ({})", reason.code, escape_text(detail)),
        None => reason.code.clone(),
    }
}

fn format_proof_result(result: &ProofResult) -> String {
    match result {
        ProofResult::Proven => "proven".to_string(),
        ProofResult::Failed { failures } => {
            let items: Vec<String> = failures
                .iter()
                .map(|failure| {
                    let mut out = failure.code.clone();
                    if let Some(system) = &failure.system {
                        out.push_str(&format!("[system={system}]"));
                    }
                    if let Some(path) = &failure.path {
                        out.push_str(&format!("[path={}]", path.display_dotted()));
                    }
                    out.push_str(&format!(": {}", escape_text(&failure.detail)));
                    out
                })
                .collect();
            format!("failed({})", items.join("; "))
        }
        ProofResult::Unprovable { reason } => format!("unprovable({})", format_reason(reason)),
        ProofResult::NotEvaluated { reason } => {
            format!("not_evaluated({})", format_reason(reason))
        }
    }
}

fn format_proof_levels(proof: &ProofLevels) -> String {
    format!(
        "schema_syntax={} structural={} value_paired={} isolation_target_path={} isolation_closure={} full_systems={}",
        format_proof_result(&proof.schema_syntax),
        format_proof_result(&proof.structural),
        format_proof_result(&proof.value_paired),
        format_proof_result(&proof.isolation_target_path),
        format_proof_result(&proof.isolation_closure),
        format_proof_result(&proof.full_systems),
    )
}

fn format_source(label: &str, source: &SourceSummary) -> String {
    format!(
        "{label}: revision={} path={} pinned={} dirty={} digest={} tree={} untracked={} (included={})",
        source.revision,
        source.source_path,
        source.pinned,
        source.dirty,
        source.digest.as_deref().unwrap_or("-"),
        source.tree.as_deref().unwrap_or("-"),
        source.untracked.count,
        source.untracked.included,
    )
}

fn format_path(path: &ConfigPath) -> String {
    path.display_dotted()
}

fn format_definition(definition: &Definition) -> String {
    format!(
        "file={} module={} priority={} strength={:?} owner={:?} effective={} value={}",
        definition.file.as_deref().unwrap_or("-"),
        definition.module.as_deref().unwrap_or("-"),
        definition
            .priority
            .map(|priority| priority.to_string())
            .unwrap_or_else(|| "-".to_string()),
        definition.strength,
        definition.owner,
        definition.effective,
        definition
            .value
            .as_ref()
            .map(format_value)
            .unwrap_or_else(|| "-".to_string()),
    )
}

fn format_state(state: &DerivedState) -> String {
    match state {
        DerivedState::EffectiveSole => "effective_sole".to_string(),
        DerivedState::EffectiveMerged => "effective_merged".to_string(),
        DerivedState::EffectiveDefault => "effective_default".to_string(),
        DerivedState::AlreadySet => "already_set".to_string(),
        DerivedState::OverrulesHand {
            files,
            shadowed_hand,
        } => format!(
            "overrules_hand(files={}, shadowed_hand={shadowed_hand})",
            files.join(",")
        ),
        DerivedState::Shadowed { files, priority } => format!(
            "shadowed(files={}, priority={})",
            files.join(","),
            priority
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string())
        ),
        DerivedState::Conflicting { files } => format!("conflicting(files={})", files.join(",")),
        DerivedState::Invalid { type_name } => format!("invalid(type={})", escape_text(type_name)),
        DerivedState::Unprovable { reason } => format!("unprovable({})", format_reason(reason)),
    }
}

fn format_change(change: &PathChange) -> String {
    let mut out = format!(
        "  {:<9} {} state={}",
        format!("{:?}", change.change).to_lowercase(),
        format_path(&change.path),
        format_state(&change.state)
    );
    if let Some(descriptor) = &change.descriptor {
        out.push_str(&format!(
            " type={} read_only={} value_paths_allowed={}",
            escape_text(&descriptor.type_name),
            descriptor.read_only,
            descriptor.value_paths_allowed
        ));
        if let Some(description) = &descriptor.description {
            out.push_str(&format!(" description=\"{}\"", escape_text(description)));
        }
    }
    if let Some(candidate) = &change.candidate {
        out.push_str(&format!(
            " candidate_defined={} candidate_value={}",
            candidate.defined,
            format_value(&candidate.value)
        ));
        if !candidate.definitions.is_empty() {
            out.push_str(" candidate_definitions=[");
            out.push_str(
                &candidate
                    .definitions
                    .iter()
                    .map(format_definition)
                    .collect::<Vec<_>>()
                    .join(" | "),
            );
            out.push(']');
        }
    }
    if let Some(base) = &change.base {
        out.push_str(&format!(
            " base_defined={} base_value={}",
            base.defined,
            format_value(&base.value)
        ));
    }
    out
}

fn render_system(system: &SystemCheckReport) {
    println!(
        "system {} [{}]",
        system.system.name,
        serde_json::to_string(&system.status)
            .unwrap_or_else(|_| "\"?\"".to_string())
            .trim_matches('"')
    );
    println!("  proof: {}", format_proof_levels(&system.proof));
    for change in &system.changes {
        println!("{}", format_change(change));
    }
    if let Some(raw) = &system.raw {
        if let Some(omitted) = &raw.omitted_reason {
            println!("  raw: omitted ({})", escape_text(omitted));
        } else {
            println!(
                "  raw: redacted={} truncated={} {}",
                raw.redacted,
                raw.truncated,
                escape_text(&raw.text)
            );
        }
    }
}

/// Renders the check report as human-readable text.
pub fn render_report(report: &CheckReport) {
    let status = serde_json::to_string(&report.status)
        .unwrap_or_else(|_| "\"?\"".to_string())
        .trim_matches('"')
        .to_string();
    println!("status: {status}");
    println!("{}", format_source("base", &report.base));
    println!("{}", format_source("candidate", &report.candidate));
    println!(
        "base_view: available={} used={} reason={}",
        report.base_view.available,
        report.base_view.used,
        report.base_view.reason.as_deref().unwrap_or("-")
    );
    println!(
        "environment: flavour={} version={} system={} pure={} impure={} ifd_allowed={} flake_config_accepted={}",
        report.environment.flavour,
        report.environment.version,
        report.environment.system,
        report.environment.pure,
        report.environment.impure,
        report.environment.ifd_allowed,
        report.environment.flake_config_accepted
    );
    println!(
        "limits: query_timeout_secs={} total_timeout_secs={} closure_timeout_secs={} concurrency={} raw_max_bytes={}",
        report.limits.query_timeout_secs,
        report.limits.total_timeout_secs,
        report.limits.closure_timeout_secs,
        report.limits.concurrency,
        report.limits.raw_max_bytes
    );
    println!(
        "coverage: surface={} discovered_via={} hidden_systems={} unsupported=[{}] limitations=[{}]",
        report.coverage.surface_id,
        report.coverage.discovered_via,
        serde_json::to_string(&report.coverage.hidden_systems)
            .unwrap_or_default()
            .trim_matches('"'),
        report.coverage.unsupported_surfaces.join(","),
        report.coverage.limitations.join(",")
    );
    println!("proof: {}", format_proof_levels(&report.proof));
    for system in &report.systems {
        render_system(system);
    }
}
