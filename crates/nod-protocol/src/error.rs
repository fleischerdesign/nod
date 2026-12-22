//! Stable protocol error model and codec/handshake failure types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use nod_domain::canonical::CanonicalError;

/// Stable protocol error kind (matching the catalog contract vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolErrorKind {
    /// Authentication or authorization failure.
    Auth,
    /// Local or platform policy refusal.
    Policy,
    /// Plan hash/plan requirement failure.
    Plan,
    /// Approval missing/invalid/expired/used.
    Approval,
    /// Capability unavailable or version mismatch.
    Capability,
    /// Transport/framing/version failure.
    Transport,
    /// Conflict/busy/authority conflict.
    Conflict,
    /// Service, peer or dependency unavailable.
    Unavailable,
    /// Deadline/timeout elapsed.
    Timeout,
    /// Invariant or internal failure.
    Internal,
}

impl ProtocolErrorKind {
    /// Stable snake_case string.
    pub fn as_str(self) -> &'static str {
        match self {
            ProtocolErrorKind::Auth => "auth",
            ProtocolErrorKind::Policy => "policy",
            ProtocolErrorKind::Plan => "plan",
            ProtocolErrorKind::Approval => "approval",
            ProtocolErrorKind::Capability => "capability",
            ProtocolErrorKind::Transport => "transport",
            ProtocolErrorKind::Conflict => "conflict",
            ProtocolErrorKind::Unavailable => "unavailable",
            ProtocolErrorKind::Timeout => "timeout",
            ProtocolErrorKind::Internal => "internal",
        }
    }
}

/// Wire error body carried by `OperationError` and other protocol errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProtocolErrorBody {
    /// Coarse error kind.
    pub kind: ProtocolErrorKind,
    /// Stable specific code.
    pub code: String,
    /// Human-readable message (never contains secrets/tokens).
    pub message: String,
    /// Whether retrying may succeed.
    #[serde(default)]
    pub retryable: bool,
    /// Optional remediation hint.
    #[serde(default)]
    pub hint: Option<String>,
    /// Optional structured safe details.
    #[serde(default)]
    pub details: Option<Value>,
}

impl ProtocolErrorBody {
    /// Builds a protocol error body.
    pub fn new(
        kind: ProtocolErrorKind,
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            kind,
            code: code.into(),
            message: message.into(),
            retryable,
            hint: None,
            details: None,
        }
    }

    /// Attaches a remediation hint.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Attaches details (sanitized when converted to wire form by callers).
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Returns a copy with secret-like detail keys removed.
    pub fn sanitized(&self) -> Self {
        let mut copy = self.clone();
        copy.details = copy.details.as_ref().map(sanitize_details);
        copy
    }

    /// Validates bounded strings and shape.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("error.code", &self.code, 128, false)?;
        validate_text("error.message", &self.message, 2048, true)?;
        if let Some(hint) = &self.hint {
            validate_text("error.hint", hint, 1024, true)?;
        }
        if let Some(details) = &self.details {
            let encoded = serde_json::to_vec(details)
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
            if encoded.len() > 16 * 1024 {
                return Err(ProtocolFailure::InvalidMessage(
                    "error details exceed 16 KiB".into(),
                ));
            }
        }
        Ok(())
    }
}

fn sanitize_details(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                let lower = key.to_ascii_lowercase();
                if [
                    "secret",
                    "token",
                    "password",
                    "passphrase",
                    "credential",
                    "private_key",
                    "privatekey",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
                {
                    continue;
                }
                out.insert(key.clone(), sanitize_details(item));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_details).collect()),
        Value::String(text) if text.len() > 512 => Value::String(format!("{}…", &text[..512])),
        other => other.clone(),
    }
}

/// Validate a text field with length/whitespace constraints.
pub fn validate_text(
    field: &str,
    value: &str,
    max_len: usize,
    allow_spaces: bool,
) -> Result<(), ProtocolFailure> {
    if value.trim().is_empty() {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} must not be empty"
        )));
    }
    if value.len() > max_len {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} exceeds {max_len} characters"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} must not contain control characters"
        )));
    }
    if !allow_spaces && value.chars().any(char::is_whitespace) {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} must not contain whitespace"
        )));
    }
    Ok(())
}

/// Local protocol/codec/handshake failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolFailure {
    /// Canonical JSON encoding/decoding failure.
    #[error("canonical JSON error: {0}")]
    Canonical(String),
    /// Frame is truncated or malformed.
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    /// Frame exceeds the protocol size limit.
    #[error("frame exceeds the {limit} byte limit")]
    FrameTooLarge {
        /// Limit in bytes.
        limit: usize,
    },
    /// Message failed validation.
    #[error("invalid protocol message: {0}")]
    InvalidMessage(String),
    /// Protocol version is unsupported.
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u32),
    /// Required feature was not negotiated.
    #[error("required feature not offered: {0}")]
    MissingFeature(String),
    /// Deadline or timeout elapsed.
    #[error("protocol deadline elapsed")]
    Timeout,
    /// Handshake verification failed.
    #[error("handshake failed: {0}")]
    Handshake(String),
    /// A replay or stale message was rejected.
    #[error("replay rejected: {0}")]
    Replay(String),
    /// Local I/O/transport failure.
    #[error("transport error: {0}")]
    Transport(String),
}

impl From<CanonicalError> for ProtocolFailure {
    fn from(error: CanonicalError) -> Self {
        ProtocolFailure::Canonical(error.to_string())
    }
}

impl ProtocolFailure {
    /// Stable protocol error body for wire mapping.
    pub fn to_error_body(&self) -> ProtocolErrorBody {
        match self {
            ProtocolFailure::Canonical(_)
            | ProtocolFailure::InvalidFrame(_)
            | ProtocolFailure::FrameTooLarge { .. }
            | ProtocolFailure::InvalidMessage(_)
            | ProtocolFailure::UnsupportedVersion(_)
            | ProtocolFailure::MissingFeature(_)
            | ProtocolFailure::Handshake(_) => ProtocolErrorBody::new(
                ProtocolErrorKind::Transport,
                "protocol.invalid",
                self.to_string(),
                false,
            ),
            ProtocolFailure::Timeout => ProtocolErrorBody::new(
                ProtocolErrorKind::Timeout,
                "protocol.timeout",
                self.to_string(),
                true,
            ),
            ProtocolFailure::Replay(_) => ProtocolErrorBody::new(
                ProtocolErrorKind::Auth,
                "protocol.replay",
                self.to_string(),
                false,
            ),
            ProtocolFailure::Transport(_) => ProtocolErrorBody::new(
                ProtocolErrorKind::Transport,
                "transport.unavailable",
                self.to_string(),
                true,
            ),
        }
    }
}
