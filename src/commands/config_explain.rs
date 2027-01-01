//! `nod config explain` (CFG-2, experimental off-by-default surface).

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{config_explain, ConfigExplainInput};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::config_layer::{
    Definition, DerivedState, ExplainReport, ObservationSummary, ProofReason, RawDetail,
    SourceSummary, SystemExplainReport, ValueRepr,
};

pub async fn execute(
    ctx: OperationsContext,
    input: ConfigExplainInput,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let result = config_explain(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigExplain.as_str(), &result)?;
    } else {
        render_report(&result.report);
    }
    Ok(())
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

fn format_observation(observation: &ObservationSummary) -> String {
    format!(
        "defined={} value={} effective_priority={} origin_available={} origin_reason={} origin_per_instance={}",
        observation.defined,
        format_value(&observation.value),
        observation
            .effective_priority
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string()),
        observation.origin_status.available,
        observation
            .origin_status
            .reason
            .as_deref()
            .map(escape_text)
            .unwrap_or_else(|| "-".to_string()),
        observation.origin_status.per_instance,
    )
}

fn render_observation(observation: &ObservationSummary) {
    println!("  observation: {}", format_observation(observation));
    if !observation.definitions.is_empty() {
        println!("  definitions:");
        for definition in &observation.definitions {
            println!("    - {}", format_definition(definition));
        }
    }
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

fn render_raw(raw: &RawDetail) {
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

fn render_system(system: &SystemExplainReport) {
    println!(
        "system {} [{}] state={}",
        system.system.name,
        serde_json::to_string(&system.status)
            .unwrap_or_default()
            .trim_matches('"'),
        format_state(&system.state)
    );
    if let Some(observation) = &system.observation {
        render_observation(observation);
    }
    if let Some(base) = &system.base_observation {
        println!("  base_observation: {}", format_observation(base));
        if !base.definitions.is_empty() {
            println!("  base_definitions:");
            for definition in &base.definitions {
                println!("    - {}", format_definition(definition));
            }
        }
    }
    if let Some(raw) = &system.raw {
        render_raw(raw);
    }
}

/// Renders the explain report as human-readable text.
pub fn render_report(report: &ExplainReport) {
    println!("path: {}", report.path.display_dotted());
    if let Some(descriptor) = &report.descriptor {
        println!(
            "descriptor: type={} structured={} read_only={} merge_strategy={} destructive={} privileged={} value_paths_allowed={} description={}",
            escape_text(&descriptor.type_name),
            descriptor.structured,
            descriptor.read_only,
            escape_text(&descriptor.merge_strategy),
            descriptor.destructive,
            descriptor.privileged,
            descriptor.value_paths_allowed,
            descriptor
                .description
                .as_deref()
                .map(|value| format!("\"{}\"", escape_text(value)))
                .unwrap_or_else(|| "-".to_string()),
        );
    }
    println!("{}", format_source("source", &report.source));
    if let Some(base) = &report.base {
        println!("{}", format_source("base", base));
    }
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
    println!(
        "reach: defined_on=[{}] effective_on=[{}] not_evaluated=[{}]",
        report.reach.defined_on.join(","),
        report.reach.effective_on.join(","),
        report
            .reach
            .not_evaluated
            .iter()
            .map(|entry| format!("{}:{}", entry.system, format_reason(&entry.reason)))
            .collect::<Vec<_>>()
            .join(",")
    );
    for system in &report.systems {
        render_system(system);
    }
}
