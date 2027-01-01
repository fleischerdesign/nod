//! CFG-4c `nod config gate` command handler.

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{config_gate, ConfigGateInput};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::config_gate::GateReport;

/// Executes `nod config gate`; exit 0 satisfied+recorded, 1 not satisfied.
pub async fn execute(
    ctx: OperationsContext,
    input: ConfigGateInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_gate(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigGate.as_str(), &result)?;
    } else {
        render_report(&result.report);
    }
    Ok(if result.report.decision.satisfied {
        0
    } else {
        1
    })
}

/// Renders a gate report as human-readable text.
pub fn render_report(report: &GateReport) {
    println!(
        "gate: satisfied={} recorded={} digest={}",
        report.decision.satisfied,
        report.recorded,
        report.gate_digest.as_deref().unwrap_or("-")
    );
    println!(
        "base={} revision={} changed=[{}] scope=[{}]",
        report.base_commit,
        report.revision_commit,
        report.changed_ids.join(","),
        report.in_scope_systems.join(",")
    );
    println!(
        "blocking=[{}]",
        report
            .decision
            .blocking
            .iter()
            .map(|failure| format!("{}: {}", failure.code, failure.detail))
            .collect::<Vec<_>>()
            .join("; ")
    );
    for system in &report.systems {
        println!(
            "system {} in_scope={} drv={} attribution={:?}",
            system.system,
            system.in_scope,
            system.drv_path.as_deref().unwrap_or("-"),
            system.attribution
        );
    }
    for drift in &report.drift {
        println!("drift {:?}", drift);
    }
}
