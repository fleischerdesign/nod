//! Central machine output, error rendering, color policy and stream lines.
//!
//! Human rendering stays in each command; JSON envelopes, NDJSON stream lines
//! and error rendering live here so stdout is exactly one envelope in
//! `--json` mode and logs never pollute it.

use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::application::contract::{ApiError, Envelope, StreamLine};
use crate::config::options::{ColorChoice, LogFormat};
use crate::domain::event::{new_instance_id, Event, EventRecord};
use crate::domain::ports::events::EventSink;
use crate::domain::time::now;

/// How results are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Human-readable rendering by the command.
    Human,
    /// Exactly one JSON envelope on stdout.
    Json,
    /// NDJSON stream lines with a final result envelope line.
    JsonStream,
}

/// Resolved global output options shared by every command.
#[derive(Debug, Clone)]
pub struct OutputOptions {
    /// Output mode.
    pub mode: OutputMode,
    /// Color choice.
    pub color: ColorChoice,
    /// Log format.
    pub log_format: LogFormat,
    /// Verbose diagnostics requested.
    pub verbose: bool,
    /// Quiet human output requested.
    pub quiet: bool,
    /// Whether ANSI color is enabled after policy resolution.
    use_color: bool,
}

impl OutputOptions {
    /// Human-mode options with no color (used by tests and simple callers).
    pub fn human() -> Self {
        Self {
            mode: OutputMode::Human,
            color: ColorChoice::Never,
            log_format: LogFormat::Text,
            verbose: false,
            quiet: false,
            use_color: false,
        }
    }

    /// Resolves global flags, rejecting incompatible combinations.
    pub fn from_flags(
        json: bool,
        json_stream: bool,
        color: ColorChoice,
        log_format: LogFormat,
        verbose: bool,
        quiet: bool,
    ) -> Result<Self, ApiError> {
        if json && json_stream {
            return Err(ApiError::invalid_input(
                "--json and --json-stream are mutually exclusive",
            ));
        }
        let mode = if json {
            OutputMode::Json
        } else if json_stream {
            OutputMode::JsonStream
        } else {
            OutputMode::Human
        };
        let use_color = resolve_color(color);
        Ok(Self {
            mode,
            color,
            log_format,
            verbose,
            quiet,
            use_color,
        })
    }

    /// Whether stdout must carry exactly one JSON envelope.
    pub fn is_json(&self) -> bool {
        self.mode == OutputMode::Json
    }

    /// Whether NDJSON stream output is requested.
    pub fn is_json_stream(&self) -> bool {
        self.mode == OutputMode::JsonStream
    }

    /// Whether any machine mode is active.
    pub fn is_machine(&self) -> bool {
        self.mode != OutputMode::Human
    }

    /// Whether ANSI color is enabled.
    pub fn use_color(&self) -> bool {
        self.use_color
    }

    /// Applies the color policy globally and initializes stderr tracing.
    pub fn install(&self) {
        colored::control::set_override(self.use_color);
        crate::telemetry::init_tracing_with(self.log_format == LogFormat::Json, self.use_color);
    }

    /// Emits one successful result in the active machine mode.
    ///
    /// Human mode is a no-op: the command renders its own output.
    pub fn emit_success<T: Serialize>(&self, operation: &str, data: &T) -> Result<(), ApiError> {
        match self.mode {
            OutputMode::Human => Ok(()),
            OutputMode::Json => {
                let envelope = Envelope::success(operation, data);
                write_json_line(&envelope)
            }
            OutputMode::JsonStream => {
                let line = StreamLine::result(Envelope::success(operation, data));
                write_json_line(&line)
            }
        }
    }

    /// Emits one NDJSON event line (no-op outside `--json-stream`).
    pub fn emit_stream_event(&self, record: &EventRecord) -> Result<(), ApiError> {
        if self.mode != OutputMode::JsonStream {
            return Ok(());
        }
        let line = StreamLine::<serde_json::Value>::event(record.clone());
        write_json_line(&line)
    }

    /// Emits an error envelope on stdout (machine mode) or to stderr (human).
    pub fn emit_error(&self, operation: &str, error: &ApiError) -> Result<(), ApiError> {
        match self.mode {
            OutputMode::Human => {
                let mut stderr = io::stderr().lock();
                let _ = writeln!(stderr, "Error: {error}");
                if let Some(setting) = &error.body.setting {
                    let _ = writeln!(stderr, "  setting: {setting}");
                }
                if error.body.raw_detail.is_some() {
                    let _ = writeln!(
                        stderr,
                        "  raw Nix output is available with --json (raw_detail)"
                    );
                }
                if let Some(next_open) = error
                    .body
                    .details
                    .as_ref()
                    .and_then(|details| details.get("next_open"))
                    .and_then(|value| value.as_str())
                {
                    let _ = writeln!(stderr, "  next_open: {next_open}");
                }
                Ok(())
            }
            OutputMode::Json => {
                let envelope: Envelope<serde_json::Value> =
                    Envelope::error(operation, error.clone());
                write_json_line(&envelope)
            }
            OutputMode::JsonStream => {
                let line: StreamLine<serde_json::Value> =
                    StreamLine::result(Envelope::error(operation, error.clone()));
                write_json_line(&line)
            }
        }
    }
}

/// Resolves the color policy: `--color` and `NO_COLOR`, with TTY detection.
pub fn resolve_color(choice: ColorChoice) -> bool {
    match choice {
        ColorChoice::Never => false,
        ColorChoice::Always => true,
        ColorChoice::Auto => io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    }
}

/// Writes one compact JSON document followed by a newline.
///
/// A broken pipe is treated as a clean end of output.
pub fn write_json_line<T: Serialize>(value: &T) -> Result<(), ApiError> {
    let text = serde_json::to_string(value)
        .map_err(|error| ApiError::internal(format!("cannot serialize output: {error}")))?;
    write_line(&text)
}

/// Writes one pre-serialized line followed by a newline.
///
/// A broken pipe is treated as a clean end of output.
pub fn write_line(line: &str) -> Result<(), ApiError> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(line.as_bytes())
        .and_then(|_| stdout.write_all(b"\n"))
        .and_then(|_| stdout.flush())
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(ApiError::internal(format!(
            "cannot write to stdout: {error}"
        ))),
    }
}

/// Event sink for CLI `--json-stream` operations.
///
/// Assigns its own stream instance id (UUID v4) and sequence starting at 1,
/// serializes each event as an NDJSON event line, and writes lines under one
/// mutex so concurrent host tasks cannot interleave or reorder them. The
/// operation writes the final result line after the use case returns, so
/// events always precede the result line.
pub struct OutputStreamSink {
    instance_id: String,
    seq: Mutex<u64>,
    writer: Arc<dyn Fn(&str) + Send + Sync>,
}

impl OutputStreamSink {
    /// Builds a sink writing to stdout through the central line writer.
    pub fn new() -> Self {
        Self::with_writer(|line| {
            let _ = write_line(line);
        })
    }

    /// Builds a sink with an explicit line writer (used by tests).
    pub fn with_writer(writer: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            instance_id: new_instance_id(),
            seq: Mutex::new(0),
            writer: Arc::new(writer),
        }
    }
}

impl Default for OutputStreamSink {
    fn default() -> Self {
        Self::new()
    }
}

impl EventSink for OutputStreamSink {
    fn emit(&self, event: Event) {
        let mut seq = match self.seq.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *seq += 1;
        let record = EventRecord {
            instance_id: self.instance_id.clone(),
            seq: *seq,
            at: now(),
            event,
        };
        let line = match StreamLine::<serde_json::Value>::event(record).to_json_line() {
            Ok(line) => line,
            Err(error) => {
                tracing::warn!(%error, "cannot serialize stream event");
                return;
            }
        };
        (self.writer)(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::contract::ApiError;

    #[test]
    fn incompatible_json_flags_are_invalid_input() {
        let error = OutputOptions::from_flags(
            true,
            true,
            ColorChoice::Never,
            LogFormat::Text,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(error.body.code, "invalid_input");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn modes_resolve_from_flags() {
        let human = OutputOptions::from_flags(
            false,
            false,
            ColorChoice::Never,
            LogFormat::Text,
            false,
            false,
        )
        .unwrap();
        assert!(!human.is_machine());

        let json = OutputOptions::from_flags(
            true,
            false,
            ColorChoice::Never,
            LogFormat::Json,
            true,
            false,
        )
        .unwrap();
        assert!(json.is_json());
        assert!(json.is_machine());

        let stream = OutputOptions::from_flags(
            false,
            true,
            ColorChoice::Never,
            LogFormat::Text,
            false,
            false,
        )
        .unwrap();
        assert!(stream.is_json_stream());
    }

    #[test]
    fn color_policy_honours_never_always_and_no_color() {
        assert!(!resolve_color(ColorChoice::Never));
        assert!(resolve_color(ColorChoice::Always));

        std::env::set_var("NO_COLOR", "1");
        assert!(!resolve_color(ColorChoice::Auto));
        std::env::remove_var("NO_COLOR");
    }

    #[test]
    fn machine_error_codes_survive_serialization() {
        let error = ApiError::scope_required("need scope");
        let envelope: Envelope<serde_json::Value> = Envelope::error("fleet_plan", error);
        let text = serde_json::to_string(&envelope).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["operation"], "fleet_plan");
        assert_eq!(value["error"]["code"], "scope.required");
    }

    #[test]
    fn output_stream_sink_sequences_event_lines_before_the_result() {
        use crate::application::contract::StreamLine;
        use crate::domain::event::Event;

        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = lines.clone();
        let sink = OutputStreamSink::with_writer(move |line| {
            captured.lock().unwrap().push(line.to_string());
        });
        sink.emit(Event::DaemonPaused {});
        sink.emit(Event::DaemonResumed {});
        let result = StreamLine::<serde_json::Value>::result(Envelope::success(
            "deploy_apply",
            serde_json::json!({ "ok": true }),
        ))
        .to_json_line()
        .unwrap();
        lines.lock().unwrap().push(result);

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 3);
        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        let final_line: serde_json::Value = serde_json::from_str(&lines[2]).unwrap();
        assert_eq!(first["type"], "event");
        assert_eq!(first["record"]["seq"], 1);
        assert_eq!(second["record"]["seq"], 2);
        assert_eq!(
            first["record"]["instance_id"],
            second["record"]["instance_id"]
        );
        assert_eq!(first["record"]["event"]["type"], "daemon_paused");
        assert_eq!(final_line["type"], "result");
        assert_eq!(final_line["ok"], true);
        assert_eq!(final_line["operation"], "deploy_apply");
    }
}
