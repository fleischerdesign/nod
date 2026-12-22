//! Structured operation events for long-running operations (P4).
//!
//! Operations emit `operation_started`, host/step `operation_progress` and a
//! terminal `operation_finished` event through the `EventSink` bound in the
//! application context. CLI `--json-stream`, MCP progress notifications and the
//! daemon journal all consume the same event stream.

use std::sync::Arc;

use crate::application::context::AppContext;
use crate::domain::event::{Event, RunId};
use crate::domain::ports::events::EventSink;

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
