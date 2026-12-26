//! Structured operation events for long-running operations (P4).
//!
//! Operations emit `operation_started`, host/step `operation_progress` and a
//! terminal `operation_finished` event through the `EventSink` bound in the
//! application context. CLI `--json-stream`, MCP progress notifications and the
//! daemon journal all consume the same event stream.

use std::sync::Arc;

use crate::context::AppContext;
use nod_domain::event::{Event, RunId};
use nod_domain::ports::events::EventSink;

/// Emits the lifecycle events of one operation run.
#[derive(Clone)]
pub struct OperationEvents {
    sink: Option<Arc<dyn EventSink>>,
    run_id: RunId,
    operation: String,
}

impl OperationEvents {
    /// Starts an operation run with a fresh run identifier.
    pub fn start(app: &AppContext, operation: impl Into<String>, hosts: Vec<String>) -> Self {
        Self::start_with_run_id(app, RunId::generate(), operation, hosts)
    }

    /// Starts an operation run with a caller-provided run identifier (used
    /// when an audit entry and its operation events must share the id).
    pub fn start_with_run_id(
        app: &AppContext,
        run_id: RunId,
        operation: impl Into<String>,
        hosts: Vec<String>,
    ) -> Self {
        let sink = app.event_sink();
        let operation = operation.into();
        if let Some(sink) = &sink {
            sink.emit(Event::OperationStarted {
                run_id: run_id.clone(),
                operation: operation.clone(),
                hosts,
            });
        }
        Self {
            sink,
            run_id,
            operation,
        }
    }

    /// The run identifier shared by this operation's events.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Emits one progress step, optionally scoped to a host.
    pub fn progress(&self, host: Option<&str>, step: &str, message: Option<&str>) {
        if let Some(sink) = &self.sink {
            sink.emit(Event::OperationProgress {
                run_id: self.run_id.clone(),
                operation: self.operation.clone(),
                host: host.map(str::to_string),
                step: step.to_string(),
                message: message.map(str::to_string),
            });
        }
    }

    /// Emits one arbitrary typed event through the bound sink.
    pub fn emit(&self, event: Event) {
        if let Some(sink) = &self.sink {
            sink.emit(event);
        }
    }

    /// Emits the terminal event for the operation.
    pub fn finish(&self, ok: bool, error: Option<String>) {
        if let Some(sink) = &self.sink {
            sink.emit(Event::OperationFinished {
                run_id: self.run_id.clone(),
                operation: self.operation.clone(),
                ok,
                error,
            });
        }
    }
}

/// Bridges typed build lifecycle hooks onto the daemon/CLI event stream.
pub struct BuildLifecycleEventBridge {
    sink: Arc<dyn EventSink>,
}

impl BuildLifecycleEventBridge {
    /// Creates a bridge over an event sink.
    pub fn new(sink: Arc<dyn EventSink>) -> Self {
        Self { sink }
    }
}

impl nod_domain::ports::build::BuildEventSinkPort for BuildLifecycleEventBridge {
    fn emit(&self, event: &nod_domain::ports::build::BuildLifecycleEvent) {
        use nod_domain::event::Event;
        use nod_domain::ports::build::BuildLifecycleEvent as E;
        let mapped = match event {
            E::PlanPreviewed {
                plan_hash,
                graph_digest,
                adapter_id,
                ..
            } => Event::BuildPlanPreviewed {
                plan_hash: plan_hash.to_string(),
                graph_digest: graph_digest.to_string(),
                adapter_id: adapter_id.to_string(),
            },
            E::PlanFallback {
                adapter_id, reason, ..
            } => Event::BuildPlanFallback {
                adapter_id: adapter_id.to_string(),
                reason: reason.clone(),
            },
            E::CampaignPlanned {
                campaign_id,
                plan_hash,
                graph_digest,
                ..
            } => Event::BuildCampaignPlanned {
                campaign_id: campaign_id.to_string(),
                plan_hash: plan_hash.to_string(),
                graph_digest: graph_digest.to_string(),
            },
            E::CampaignStarted {
                campaign_id,
                plan_hash,
                ..
            } => Event::BuildCampaignStarted {
                campaign_id: campaign_id.to_string(),
                plan_hash: plan_hash.to_string(),
            },
            E::CampaignResumed {
                campaign_id,
                plan_hash,
                resume_count,
                ..
            } => Event::BuildCampaignResumed {
                campaign_id: campaign_id.to_string(),
                plan_hash: plan_hash.to_string(),
                resume_count: *resume_count,
            },
            E::CampaignCompleted {
                campaign_id,
                plan_hash,
                ..
            } => Event::BuildCampaignCompleted {
                campaign_id: campaign_id.to_string(),
                plan_hash: plan_hash.to_string(),
            },
            E::CampaignFailed {
                campaign_id,
                plan_hash,
                failure,
                ..
            } => Event::BuildCampaignFailed {
                campaign_id: campaign_id.to_string(),
                plan_hash: plan_hash.to_string(),
                code: failure.code.clone(),
                detail: failure.detail.clone(),
            },
            E::CampaignCancelled {
                campaign_id,
                plan_hash,
                detail,
                ..
            } => Event::BuildCampaignCancelled {
                campaign_id: campaign_id.to_string(),
                plan_hash: plan_hash.to_string(),
                detail: detail.clone(),
            },
            E::LeaseIssued {
                campaign_id,
                lease_id,
                step_ids,
                builder_node_id,
                fencing_token,
                ..
            } => Event::BuildLeaseIssued {
                campaign_id: campaign_id.to_string(),
                lease_id: lease_id.to_string(),
                step_ids: step_ids.iter().map(ToString::to_string).collect(),
                builder_node_id: builder_node_id.to_hex(),
                fencing_token: *fencing_token,
            },
            E::LeaseAccepted {
                campaign_id,
                lease_id,
                fencing_token,
                ..
            } => Event::BuildLeaseAccepted {
                campaign_id: campaign_id.to_string(),
                lease_id: lease_id.to_string(),
                fencing_token: *fencing_token,
            },
            E::LeaseRejected {
                campaign_id,
                lease_id,
                detail,
                ..
            } => Event::BuildLeaseRejected {
                campaign_id: campaign_id.to_string(),
                lease_id: lease_id.to_string(),
                detail: detail.clone(),
            },
            E::LeaseExpired {
                campaign_id,
                lease_id,
                fencing_token,
                ..
            } => Event::BuildLeaseExpired {
                campaign_id: campaign_id.to_string(),
                lease_id: lease_id.to_string(),
                fencing_token: *fencing_token,
            },
            E::LeaseCancelled {
                campaign_id,
                lease_id,
                fencing_token,
                ..
            } => Event::BuildLeaseCancelled {
                campaign_id: campaign_id.to_string(),
                lease_id: lease_id.to_string(),
                fencing_token: *fencing_token,
            },
            E::StepQueued {
                campaign_id,
                step_id,
                ..
            } => Event::BuildStepQueued {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
            },
            E::StepReady {
                campaign_id,
                step_id,
                ..
            } => Event::BuildStepReady {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
            },
            E::StepAssigned {
                campaign_id,
                step_id,
                lease_id,
                builder_node_id,
                fencing_token,
                ..
            } => Event::BuildStepAssigned {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
                lease_id: lease_id.to_string(),
                builder_node_id: builder_node_id.to_hex(),
                fencing_token: *fencing_token,
            },
            E::StepRunning {
                campaign_id,
                step_id,
                lease_id,
                fencing_token,
                ..
            } => Event::BuildStepRunning {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
                lease_id: lease_id.to_string(),
                fencing_token: *fencing_token,
            },
            E::StepCached {
                campaign_id,
                step_id,
                ..
            } => Event::BuildStepCached {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
            },
            E::StepVerified {
                campaign_id,
                step_id,
                verification,
                ..
            } => Event::BuildStepVerified {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
                mode: verification.mode.as_str().to_string(),
                verified: verification.verified,
            },
            E::StepFailed {
                campaign_id,
                step_id,
                failure,
                ..
            } => Event::BuildStepFailed {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
                code: failure.code.clone(),
                detail: failure.detail.clone(),
            },
            E::StepRetried {
                campaign_id,
                step_id,
                attempt,
                failure,
                ..
            } => Event::BuildStepRetried {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
                attempt: *attempt,
                code: failure.code.clone(),
                detail: failure.detail.clone(),
            },
            E::StepCompleted {
                campaign_id,
                step_id,
                ..
            } => Event::BuildStepCompleted {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
            },
            E::VerificationFailed {
                campaign_id,
                step_id,
                detail,
                ..
            } => Event::BuildVerificationFailed {
                campaign_id: campaign_id.to_string(),
                step_id: step_id.to_string(),
                detail: detail.clone(),
            },
            E::PolicyDenied { action, detail, .. } => Event::BuildPolicyDenied {
                action: action.clone(),
                detail: detail.clone(),
            },
            E::Revoked {
                campaign_id,
                node_id,
                detail,
                ..
            } => Event::BuildRevoked {
                campaign_id: campaign_id.as_ref().map(ToString::to_string),
                node_id: node_id.map(|id| id.to_hex()),
                detail: detail.clone(),
            },
        };
        self.sink.emit(mapped);
    }
}
