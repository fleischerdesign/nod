//! Machine-facing contract: envelopes, typed errors, exit codes and stream lines.
//!
//! Every operation adapter (CLI `--json`, MCP, control clients) speaks this
//! shape. The CLI's human rendering stays separate.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use nod_domain::errors::NodError;
use nod_domain::event::EventRecord;
use nod_domain::nix_diagnostics;
use nod_domain::ports::daemon_control::DaemonControlError;
use nod_domain::time::Timestamp;

/// Public schema version of the machine contract.
pub const SCHEMA_VERSION: u32 = 1;

/// Stable error classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Request input is malformed or violates a scope rule.
    InvalidInput,
    /// Configuration, flake metadata or target resolution failure.
    Config,
    /// Nix evaluation or build failure.
    Evaluation,
    /// Transfer, activation or rollback failure.
    Deployment,
    /// Reachability or post-activation verification failure.
    HealthCheck,
    /// Authentication or authorization failure.
    Auth,
    /// Secret verification or rekeying failure.
    Secret,
    /// The operation refused to act before touching anything.
    Refused,
    /// Provider protocol or execution failure.
    Provider,
    /// Provider rate limit.
    RateLimited,
    /// A required service or endpoint is unavailable.
    Unavailable,
    /// A resource or service is temporarily busy.
    Busy,
    /// Requested target, cursor or resource was not found.
    NotFound,
    /// Protocol or version incompatibility.
    Protocol,
    /// Capability unavailable, version mismatch or precondition failure.
    Capability,
    /// Node transport unavailable, offline or protocol failure.
    Transport,
    /// Concurrent or conflicting operation/authority state.
    Conflict,
    /// Operation deadline elapsed.
    Timeout,
    /// Invariant or unexpected internal failure.
    Internal,
}

impl ErrorKind {
    /// Stable snake_case string.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::InvalidInput => "invalid_input",
            ErrorKind::Config => "config",
            ErrorKind::Evaluation => "evaluation",
            ErrorKind::Deployment => "deployment",
            ErrorKind::HealthCheck => "health_check",
            ErrorKind::Auth => "auth",
            ErrorKind::Secret => "secret",
            ErrorKind::Refused => "refused",
            ErrorKind::Provider => "provider",
            ErrorKind::RateLimited => "rate_limited",
            ErrorKind::Unavailable => "unavailable",
            ErrorKind::Busy => "busy",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Protocol => "protocol",
            ErrorKind::Capability => "capability",
            ErrorKind::Transport => "transport",
            ErrorKind::Conflict => "conflict",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Internal => "internal",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Machine-readable error body carried by error envelopes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorBody {
    /// Coarse error kind.
    pub kind: ErrorKind,
    /// Stable specific code; defaults to the kind string.
    pub code: String,
    /// Human-readable message.
    pub message: String,
    /// Whether retrying may succeed.
    pub retryable: bool,
    /// Optional remediation hint.
    #[serde(default)]
    pub hint: Option<String>,
    /// Optional structured details.
    #[serde(default)]
    pub details: Option<Value>,
    /// Setting path extracted from an evaluation/Nix error, when known
    /// (ADR-098).
    #[serde(default)]
    pub setting: Option<String>,
    /// Bounded raw Nix output (last 16 KiB) for evaluation errors, kept as
    /// detail instead of the primary message (ADR-098).
    #[serde(default)]
    pub raw_detail: Option<String>,
}

/// Success envelope body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SuccessEnvelope<T> {
    /// Contract schema version.
    #[schemars(extend("const" = 1))]
    pub schema_version: u32,
    /// Always `true`.
    #[schemars(extend("const" = true))]
    pub ok: bool,
    /// Operation id.
    pub operation: String,
    /// Operation output.
    pub data: T,
}

/// Error envelope body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorEnvelope {
    /// Contract schema version.
    #[schemars(extend("const" = 1))]
    pub schema_version: u32,
    /// Always `false`.
    #[schemars(extend("const" = false))]
    pub ok: bool,
    /// Operation id.
    pub operation: String,
    /// Error details.
    pub error: ErrorBody,
}

/// One machine-facing result envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(extend("type" = "object"))]
pub enum Envelope<T> {
    /// Successful result.
    Success(SuccessEnvelope<T>),
    /// Failed result.
    Error(ErrorEnvelope),
}

impl<T> Envelope<T> {
    /// Builds a success envelope for `operation`.
    pub fn success(operation: impl Into<String>, data: T) -> Self {
        Envelope::Success(SuccessEnvelope {
            schema_version: SCHEMA_VERSION,
            ok: true,
            operation: operation.into(),
            data,
        })
    }

    /// Builds an error envelope for `operation`.
    pub fn error(operation: impl Into<String>, error: ApiError) -> Self {
        Envelope::Error(ErrorEnvelope {
            schema_version: SCHEMA_VERSION,
            ok: false,
            operation: operation.into(),
            error: *error.body,
        })
    }

    /// Whether this envelope is a success.
    pub fn is_ok(&self) -> bool {
        matches!(self, Envelope::Success(_))
    }

    /// The operation id.
    pub fn operation(&self) -> &str {
        match self {
            Envelope::Success(success) => &success.operation,
            Envelope::Error(error) => &error.operation,
        }
    }
}

/// Typed application/control error converted into an [`ErrorBody`].
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    /// Machine-readable body (boxed so `Result<T, ApiError>` stays small).
    pub body: Box<ErrorBody>,
}

impl ApiError {
    fn new(
        kind: ErrorKind,
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            body: Box::new(ErrorBody {
                kind,
                code: code.into(),
                message: message.into(),
                retryable,
                hint: None,
                details: None,
                setting: None,
                raw_detail: None,
            }),
        }
    }

    /// Invalid input with the default code.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, "invalid_input", message, false)
    }

    /// Invalid input with a specific stable code.
    pub fn invalid_input_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, code, message, false)
    }

    /// Target/resource not found.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, "not_found", message, false)
    }

    /// Not found with a specific stable code.
    pub fn not_found_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, code, message, false)
    }

    /// Protocol error with the default code.
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, "protocol", message, false)
    }

    /// Unavailable with the default code.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unavailable, "unavailable", message, true)
    }

    /// Capability routing/execution error.
    pub fn capability(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self::new(ErrorKind::Capability, code, message, retryable)
    }

    /// Transport error.
    pub fn transport(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self::new(ErrorKind::Transport, code, message, retryable)
    }

    /// Conflict error.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, "conflict", message, true)
    }

    /// Timeout error.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Timeout, "timeout", message, true)
    }

    /// Busy with the default code.
    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Busy, "busy", message, true)
    }

    /// Refused operation.
    pub fn refused(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "refused", message, false)
    }

    /// Deployment failure.
    pub fn deployment(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Deployment, "deployment", message, false)
    }

    /// Provider failure.
    pub fn provider(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Provider, "provider", message, false)
    }

    /// Configuration failure.
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, "config", message, false)
    }

    /// Internal invariant failure.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, "internal", message, false)
    }

    /// Daemon is paused.
    pub fn paused(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "daemon.paused", detail, false)
    }

    /// Daemon is draining.
    pub fn draining(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "daemon.draining", detail, false)
    }

    /// Daemon is still starting.
    pub fn starting(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unavailable, "daemon.starting", detail, true)
    }

    /// Protocol/version mismatch.
    pub fn version_mismatch(detail: impl Into<String>) -> Self {
        Self::new(
            ErrorKind::Protocol,
            "daemon.version_mismatch",
            detail,
            false,
        )
    }

    /// Daemon protocol error.
    pub fn daemon_protocol_error(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, "daemon.protocol_error", detail, false)
    }

    /// Event cursor expired or unknown.
    pub fn cursor_expired(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, "daemon.cursor_expired", detail, false)
    }

    /// Event subscription lagged behind the ring buffer.
    pub fn subscription_lagged(detail: impl Into<String>) -> Self {
        Self::new(
            ErrorKind::Unavailable,
            "daemon.subscription_lagged",
            detail,
            true,
        )
    }

    /// Control peer is unauthorized.
    pub fn unauthorized(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, "control.unauthorized", detail, false)
    }

    /// Agent token is invalid or revoked.
    pub fn auth_invalid_token(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, "auth.invalid_token", detail, false)
    }

    /// Agent token is bound to another OS user.
    pub fn auth_owner_mismatch(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, "auth.owner_mismatch", detail, false)
    }

    /// Agent token resolution failed because the local daemon is unavailable.
    pub fn auth_unavailable(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, "auth.unavailable", detail, false)
    }

    /// Daemon-backed audit is unavailable.
    pub fn audit_unavailable(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unavailable, "audit.unavailable", detail, true)
    }

    /// Target host deployment lock is busy.
    pub fn host_busy(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Busy, "host.busy", detail, true)
    }

    /// Governance policy denied the operation.
    pub fn policy_denied(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "policy.denied", detail, false)
    }

    /// The operation is outside a policy maintenance window.
    pub fn policy_window_closed(detail: impl Into<String>, next_open: Option<Timestamp>) -> Self {
        let mut api = Self::new(ErrorKind::Refused, "policy.window_closed", detail, true);
        let next_open = next_open
            .map(|value| serde_json::to_value(value).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
        api.body.details = Some(serde_json::json!({ "next_open": next_open }));
        api
    }

    /// The resolved host count exceeds a policy's blast-radius limit.
    pub fn policy_max_hosts(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "policy.max_hosts", detail, false)
    }

    /// The operation requires an approval that was not supplied.
    pub fn policy_approval_required(detail: impl Into<String>) -> Self {
        Self::new(
            ErrorKind::Refused,
            "policy.approval_required",
            detail,
            false,
        )
    }

    /// A supplied approval was missing, used, expired or otherwise invalid.
    pub fn policy_approval_invalid(detail: impl Into<String>, reason: impl Into<String>) -> Self {
        let mut api = Self::new(ErrorKind::Refused, "policy.approval_invalid", detail, false);
        api.body.details = Some(serde_json::json!({ "reason": reason.into() }));
        api
    }

    /// A plan hash is required but was not supplied.
    pub fn plan_required(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "plan.required", detail, false)
    }

    /// A supplied plan hash does not match the freshly computed plan.
    pub fn plan_mismatch(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "plan.mismatch", detail, false)
    }

    /// The capability cannot be bound to a plan hash (rollback).
    pub fn plan_unsupported(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "plan.unsupported", detail, false)
    }

    /// Daemon is unavailable.
    pub fn daemon_unavailable(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unavailable, "daemon.unavailable", detail, true)
    }

    /// Daemon is busy with an activity.
    pub fn daemon_busy(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Busy, "daemon.busy", detail, true)
    }

    /// A required scope was not supplied.
    pub fn scope_required(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, "scope.required", detail, false)
    }

    /// A scope named a host that does not exist.
    pub fn scope_unknown_host(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, "scope.unknown_host", detail, false)
    }

    /// MCP server was started read-only and the tool is mutating.
    pub fn read_only(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, "mcp.read_only", detail, false)
    }

    /// Attaches a remediation hint.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.body.hint = Some(hint.into());
        self
    }

    /// Attaches structured details.
    pub fn with_details(mut self, details: Value) -> Self {
        self.body.details = Some(details);
        self
    }

    /// Attaches structured details when present.
    pub fn with_optional_details(mut self, details: Option<Value>) -> Self {
        if details.is_some() {
            self.body.details = details;
        }
        self
    }

    /// Attaches the setting path responsible for the error.
    pub fn with_setting(mut self, setting: impl Into<String>) -> Self {
        self.body.setting = Some(setting.into());
        self
    }

    /// Attaches bounded raw Nix output detail.
    pub fn with_raw_detail(mut self, raw_detail: impl Into<String>) -> Self {
        self.body.raw_detail = Some(raw_detail.into());
        self
    }

    /// Process exit code for this error.
    ///
    /// 0 success; 1 operation failure; 2 invalid input/config/not found;
    /// 3 refused; 4 unavailable/busy/protocol.
    pub fn exit_code(&self) -> u8 {
        match self.body.kind {
            ErrorKind::InvalidInput | ErrorKind::Config | ErrorKind::NotFound => 2,
            ErrorKind::Refused => 3,
            ErrorKind::Unavailable
            | ErrorKind::Busy
            | ErrorKind::Protocol
            | ErrorKind::Capability
            | ErrorKind::Transport
            | ErrorKind::Conflict
            | ErrorKind::Timeout => 4,
            ErrorKind::Evaluation
            | ErrorKind::Deployment
            | ErrorKind::HealthCheck
            | ErrorKind::Auth
            | ErrorKind::Secret
            | ErrorKind::Provider
            | ErrorKind::RateLimited
            | ErrorKind::Internal => 1,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.body.message)?;
        if let Some(hint) = &self.body.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

impl From<NodError> for ApiError {
    fn from(error: NodError) -> Self {
        let message = error.to_string();
        match error {
            NodError::Evaluation { detail } => {
                let diagnostic = nix_diagnostics::classify(&detail);
                let mut api = Self::new(
                    ErrorKind::Evaluation,
                    "evaluation",
                    diagnostic.message,
                    false,
                );
                api.body.setting = diagnostic.setting;
                if !detail.is_empty() {
                    api.body.raw_detail = Some(nix_diagnostics::tail_detail(&detail));
                }
                api
            }
            NodError::Deployment { .. } => {
                Self::new(ErrorKind::Deployment, "deployment", message, false)
            }
            NodError::Config { .. } => Self::new(ErrorKind::Config, "config", message, false),
            NodError::HealthCheck { .. } => {
                Self::new(ErrorKind::HealthCheck, "health_check", message, true)
            }
            NodError::Auth { .. } => Self::new(ErrorKind::Auth, "auth", message, false),
            NodError::Secret { .. } => Self::new(ErrorKind::Secret, "secret", message, false),
            NodError::Refused {
                detail,
                code,
                hosts,
            } => {
                let mut api = Self::new(ErrorKind::Refused, code, detail, false);
                if !hosts.is_empty() {
                    api = api.with_details(serde_json::json!({ "hosts": hosts }));
                }
                api
            }
            NodError::Internal { .. } => Self::new(ErrorKind::Internal, "internal", message, false),
            NodError::Provider { .. } => Self::new(ErrorKind::Provider, "provider", message, false),
            NodError::RateLimited {
                retry_after_secs, ..
            } => {
                let mut api = Self::new(ErrorKind::RateLimited, "rate_limited", message, true);
                if let Some(seconds) = retry_after_secs {
                    api = api.with_details(serde_json::json!({ "retry_after_secs": seconds }));
                }
                api
            }
            NodError::Busy { .. } => Self::new(ErrorKind::Busy, "host.busy", message, true),
            NodError::Unavailable { .. } => {
                Self::new(ErrorKind::Unavailable, "unavailable", message, true)
            }
            NodError::Policy {
                code,
                detail,
                retryable,
                reason,
                next_open,
            } => {
                if code == "daemon.unavailable" {
                    return Self::daemon_unavailable(detail);
                }
                if code == "audit.unavailable" {
                    return Self::audit_unavailable(detail);
                }
                if code == "auth.invalid_token" {
                    return Self::auth_invalid_token(detail);
                }
                if code == "auth.owner_mismatch" {
                    return Self::auth_owner_mismatch(detail);
                }
                if code == "auth.unavailable" {
                    return Self::auth_unavailable(detail);
                }
                if code == "control.unauthorized" {
                    return Self::unauthorized(detail);
                }
                let mut api = Self::new(ErrorKind::Refused, code.clone(), detail, retryable);
                let mut details = serde_json::Map::new();
                if let Some(reason) = reason {
                    details.insert("reason".into(), Value::String(reason));
                }
                if code == "policy.window_closed" {
                    let next = next_open
                        .map(|value| serde_json::to_value(value).unwrap_or(Value::Null))
                        .unwrap_or(Value::Null);
                    details.insert("next_open".into(), next);
                } else if let Some(next_open) = next_open {
                    details.insert(
                        "next_open".into(),
                        serde_json::to_value(next_open).unwrap_or(Value::Null),
                    );
                }
                if !details.is_empty() {
                    api = api.with_details(Value::Object(details));
                }
                api
            }
            NodError::Artifact { code, detail } => {
                let (kind, retryable) = if code.starts_with("artifact.trust")
                    || code.starts_with("artifact.signature")
                {
                    (ErrorKind::Auth, false)
                } else if code.starts_with("artifact.unavailable") {
                    (ErrorKind::Unavailable, true)
                } else if code.starts_with("artifact.busy") {
                    (ErrorKind::Busy, true)
                } else if code.starts_with("artifact.invalid") {
                    (ErrorKind::InvalidInput, false)
                } else {
                    (ErrorKind::Deployment, false)
                };
                Self::new(kind, code, detail, retryable)
            }
            NodError::StorePath { code, detail } => {
                let (kind, retryable) = match code.as_str() {
                    "store.invalid" | "store.path" => (ErrorKind::InvalidInput, false),
                    "store.trust.node"
                    | "store.trust.signature"
                    | "store.trust.nix"
                    | "store.trust.nix.revoked"
                    | "store.denied" => (ErrorKind::Auth, false),
                    "store.unavailable.feature" => (ErrorKind::Unavailable, false),
                    "store.unavailable" => (ErrorKind::Unavailable, true),
                    "store.timeout" => (ErrorKind::Timeout, true),
                    "store.busy" => (ErrorKind::Busy, true),
                    "store.rate_limited" => (ErrorKind::RateLimited, true),
                    "store.conflict" => (ErrorKind::Conflict, false),
                    "store.staging.quota" => (ErrorKind::Unavailable, false),
                    "store.cancelled" => (ErrorKind::Deployment, false),
                    _ => (ErrorKind::Deployment, false),
                };
                Self::new(kind, code, detail, retryable)
            }
            NodError::Capability { code, detail } => {
                let retryable =
                    code != "capability.unavailable" && code != "capability.version_mismatch";
                Self::new(ErrorKind::Capability, code, detail, retryable)
            }
            NodError::Transport { code, detail } => {
                let retryable = code != "transport.protocol";
                Self::new(ErrorKind::Transport, code, detail, retryable)
            }
            NodError::Unauthorized { detail } => {
                Self::new(ErrorKind::Auth, "auth.unauthorized", detail, false)
            }
            NodError::Conflict { detail } => {
                Self::new(ErrorKind::Conflict, "conflict", detail, true)
            }
            NodError::Timeout { detail } => Self::new(ErrorKind::Timeout, "timeout", detail, true),
            NodError::GitOps { code, detail } => Self::new(ErrorKind::Refused, code, detail, false),
            NodError::Build(error) => {
                let code = error.code();
                let detail = error.detail().to_string();
                let retryable = error.is_retryable();
                let kind = match code {
                    "build.graph_invalid" => ErrorKind::InvalidInput,
                    "build.plan_mismatch"
                    | "build.resume_mismatch"
                    | "build.state_inconsistent" => ErrorKind::Conflict,
                    "build.adapter_unsupported"
                    | "build.not_distributable"
                    | "build.verification_unsupported"
                    | "build.feature_unsupported"
                    | "build.no_eligible_builder"
                    | "build.policy_denied"
                    | "build.approval_required" => ErrorKind::Refused,
                    "build.input_untrusted"
                    | "build.builder_untrusted"
                    | "build.authority_lost" => ErrorKind::Auth,
                    "build.input_unavailable"
                    | "build.builder_offline"
                    | "build.slot_exhausted"
                    | "build.quota_exceeded"
                    | "build.disk_full" => ErrorKind::Unavailable,
                    "build.lease_expired"
                    | "build.lease_conflict"
                    | "build.stale_fencing"
                    | "build.output_conflict" => ErrorKind::Conflict,
                    "build.timeout" => ErrorKind::Timeout,
                    "build.cancelled" => ErrorKind::Refused,
                    _ => ErrorKind::Deployment,
                };
                Self::new(kind, code, detail, retryable)
            }
            NodError::Authorization { code, detail } => {
                Self::new(ErrorKind::Refused, code, detail, false)
            }
            NodError::Enrollment(error) => {
                let kind = match error.api_kind() {
                    nod_domain::enrollment::EnrollmentApiKind::InvalidInput => {
                        ErrorKind::InvalidInput
                    }
                    nod_domain::enrollment::EnrollmentApiKind::Auth => ErrorKind::Auth,
                    nod_domain::enrollment::EnrollmentApiKind::Unavailable => {
                        ErrorKind::Unavailable
                    }
                    nod_domain::enrollment::EnrollmentApiKind::RateLimited => {
                        ErrorKind::RateLimited
                    }
                    nod_domain::enrollment::EnrollmentApiKind::Busy => ErrorKind::Busy,
                    nod_domain::enrollment::EnrollmentApiKind::Refused => ErrorKind::Refused,
                    nod_domain::enrollment::EnrollmentApiKind::Conflict => ErrorKind::Conflict,
                    nod_domain::enrollment::EnrollmentApiKind::Internal => ErrorKind::Internal,
                    nod_domain::enrollment::EnrollmentApiKind::Config => ErrorKind::Config,
                    nod_domain::enrollment::EnrollmentApiKind::Capability => ErrorKind::Capability,
                    nod_domain::enrollment::EnrollmentApiKind::NotFound => ErrorKind::NotFound,
                };
                Self::new(kind, error.code(), error.to_string(), error.retryable())
            }
            NodError::ConfigLayer { code, detail } => {
                let (kind, retryable) = match code.as_str() {
                    "config.feature_disabled"
                    | "config.base_unavailable"
                    | "config.base_equal"
                    | "config.lock_unusable" => (ErrorKind::Config, false),
                    "config.unsupported_surface"
                    | "config.impure"
                    | "config.secret_redaction_failed"
                    | "config.anchor_missing"
                    | "config.loader_unrecognized"
                    | "config.value_kind_unsupported"
                    | "config.locked_by_hand"
                    | "config.shadowed_by_hand"
                    | "config.reserved_path"
                    | "config.secret_value_refused"
                    | "config.intent_dirty"
                    | "config.layout_unsupported"
                    | "config.anchor_incomplete"
                    | "config.head_detached"
                    | "config.branch_exists"
                    | "config.commit_tree_mismatch"
                    | "config.evidence_missing"
                    | "config.undo_unsupported"
                    | "config.undo_conflict"
                    | "config.layout_frozen"
                    | "config.loader_upgrade_required"
                    | "config.freeze_ack_required"
                    | "config.snapshot_base_diverges"
                    | "config.snapshot_unrepresentable"
                    | "config.selector_circular"
                    | "config.module_not_imported"
                    | "config.module_graph_unavailable"
                    | "config.package_unavailable"
                    | "config.adopt_collection_unsupported"
                    | "config.adopt_priority_unsupported"
                    | "config.adopt_not_hand_owned"
                    | "config.adopt_value_unrepresentable"
                    | "config.adopt_value_diverges"
                    | "config.patch_path_refused"
                    | "config.patch_does_not_apply"
                    | "config.release_no_hand_definition"
                    | "config.detach_no_hand_definition"
                    | "config.apply_gate_dirty_checkout"
                    | "config.apply_gate_missing"
                    | "config.apply_gate_stale"
                    | "config.apply_gate_drv_mismatch"
                    | "config.apply_gate_target_unknown"
                    | "config.apply_gate_base_mismatch"
                    | "config.apply_gate_path_unsupported"
                    | "config.gate_base_not_ancestor"
                    | "config.policy_subject_too_large"
                    | "config.policy_subject_unavailable"
                    | "config.evidence_mismatch" => (ErrorKind::Refused, false),
                    "config.invalid_path"
                    | "config.ambiguous_option"
                    | "config.intent_invalid"
                    | "config.duplicate_claim"
                    | "config.op_mismatch"
                    | "config.value_type_mismatch"
                    | "config.refresh_not_applicable"
                    | "config.branch_invalid"
                    | "config.patch_invalid"
                    | "config.gate_base_invalid" => (ErrorKind::InvalidInput, false),
                    "config.option_not_found"
                    | "config.system_not_found"
                    | "config.no_systems"
                    | "config.intent_not_found"
                    | "config.snapshot_element_absent"
                    | "config.selector_empty"
                    | "config.package_not_found" => (ErrorKind::NotFound, false),
                    "config.selector_inventory_unavailable" => (ErrorKind::Capability, true),
                    "config.intents_ignored"
                    | "config.repository_unsupported"
                    | "config.git_identity_missing" => (ErrorKind::Config, false),
                    "config.query_unsupported"
                    | "config.ifd_unavailable"
                    | "config.evaluator_incompatible" => (ErrorKind::Capability, false),
                    "config.evaluation_timeout" => (ErrorKind::Timeout, true),
                    "config.concurrent_modification" => (ErrorKind::Conflict, true),
                    "config.workspace_locked" => (ErrorKind::Busy, true),
                    "config.write_failed"
                    | "config.restore_failed"
                    | "config.commit_failed"
                    | "config.signing_failed" => (ErrorKind::Internal, false),
                    "config.head_moved" => (ErrorKind::Conflict, true),
                    "config.evaluation_failed" => (ErrorKind::Evaluation, false),
                    "config.invalid_result" => (ErrorKind::Internal, false),
                    _ => (ErrorKind::Config, false),
                };
                let api = Self::new(kind, code.clone(), detail, retryable);
                if code == "config.evidence_missing" {
                    api.with_hint(
                        "run `nod config commit --reprove` to prove and commit the current intent changes",
                    )
                } else if code == "config.loader_upgrade_required" {
                    api.with_hint(
                        "run `nod config init --upgrade` to upgrade the repository loader to v2",
                    )
                } else if code == "config.freeze_ack_required" {
                    api.with_hint("pass --freeze to acknowledge the snapshot override/remove")
                } else {
                    api
                }
            }
            NodError::CursorExpired {
                detail,
                earliest_cursor,
                latest_cursor,
            } => {
                let mut api = Self::cursor_expired(detail);
                let mut details = serde_json::Map::new();
                if let Some(earliest) = earliest_cursor {
                    details.insert(
                        "earliest_cursor".into(),
                        serde_json::Value::String(earliest),
                    );
                }
                if let Some(latest) = latest_cursor {
                    details.insert("latest_cursor".into(), serde_json::Value::String(latest));
                }
                if !details.is_empty() {
                    api = api.with_details(serde_json::Value::Object(details));
                }
                api
            }
        }
    }
}

impl From<nod_domain::artifact::ArtifactError> for ApiError {
    fn from(error: nod_domain::artifact::ArtifactError) -> Self {
        Self::from(NodError::from(error))
    }
}

impl From<nod_domain::store_path::StorePathError> for ApiError {
    fn from(error: nod_domain::store_path::StorePathError) -> Self {
        Self::from(NodError::from(error))
    }
}

impl From<DaemonControlError> for ApiError {
    fn from(error: DaemonControlError) -> Self {
        match error {
            DaemonControlError::Unavailable(detail) => Self::daemon_unavailable(detail),
            DaemonControlError::Starting => {
                Self::starting("daemon is starting and not ready for control requests")
            }
            DaemonControlError::Busy(detail) => Self::daemon_busy(detail),
            DaemonControlError::Paused => Self::paused("daemon is paused"),
            DaemonControlError::Draining => Self::draining("daemon is draining"),
            DaemonControlError::VersionMismatch(detail) => Self::version_mismatch(detail),
            DaemonControlError::ProtocolError(detail) => Self::daemon_protocol_error(detail),
            DaemonControlError::CursorExpired { detail, details } => {
                Self::cursor_expired(detail).with_optional_details(details)
            }
            DaemonControlError::SubscriptionLagged => {
                Self::subscription_lagged("event subscription lagged behind the journal")
            }
            DaemonControlError::Unauthorized(detail) => Self::unauthorized(detail),
            DaemonControlError::InvalidToken(detail) => Self::auth_invalid_token(detail),
            DaemonControlError::OwnerMismatch(detail) => Self::auth_owner_mismatch(detail),
            DaemonControlError::ApprovalInvalid { detail, reason } => {
                Self::policy_approval_invalid(detail, reason)
            }
            DaemonControlError::ApprovalRequired(detail) => Self::policy_approval_required(detail),
            DaemonControlError::AuditUnavailable(detail) => Self::audit_unavailable(detail),
            DaemonControlError::NotFound(detail) => Self::not_found(detail),
            DaemonControlError::InvalidInput(detail) => Self::invalid_input(detail),
            DaemonControlError::Config(detail) => Self::config(detail),
            DaemonControlError::Internal(detail) => Self::internal(detail),
            DaemonControlError::BusyActivity(activity) => Self::new(
                ErrorKind::Busy,
                "daemon.busy",
                format!("daemon is busy with {activity}"),
                true,
            )
            .with_details(serde_json::json!({ "activity": activity })),
        }
    }
}

impl From<ErrorBody> for DaemonControlError {
    fn from(body: ErrorBody) -> Self {
        Self::from(ApiError {
            body: Box::new(body),
        })
    }
}

impl From<ApiError> for DaemonControlError {
    fn from(api: ApiError) -> Self {
        let detail = api.body.message.clone();
        let details = api.body.details.clone();
        match api.body.code.as_str() {
            "daemon.unavailable" => DaemonControlError::Unavailable(detail),
            "daemon.starting" => DaemonControlError::Starting,
            "daemon.busy" => {
                if let Some(activity) = details
                    .as_ref()
                    .and_then(|value| value.get("activity"))
                    .and_then(serde_json::Value::as_str)
                {
                    DaemonControlError::BusyActivity(activity.to_string())
                } else {
                    DaemonControlError::Busy(detail)
                }
            }
            "daemon.paused" => DaemonControlError::Paused,
            "daemon.draining" => DaemonControlError::Draining,
            "daemon.version_mismatch" => DaemonControlError::VersionMismatch(detail),
            "daemon.protocol_error" => DaemonControlError::ProtocolError(detail),
            "daemon.cursor_expired" => DaemonControlError::CursorExpired { detail, details },
            "daemon.subscription_lagged" => DaemonControlError::SubscriptionLagged,
            "control.unauthorized" => DaemonControlError::Unauthorized(detail),
            "auth.invalid_token" => DaemonControlError::InvalidToken(detail),
            "auth.owner_mismatch" => DaemonControlError::OwnerMismatch(detail),
            "auth.unavailable" => DaemonControlError::Unavailable(detail),
            "policy.approval_required" => DaemonControlError::ApprovalRequired(detail),
            "policy.approval_invalid" => DaemonControlError::ApprovalInvalid {
                reason: details
                    .as_ref()
                    .and_then(|value| value.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("invalid")
                    .to_string(),
                detail,
            },
            "audit.unavailable" => DaemonControlError::AuditUnavailable(detail),
            "scope.unknown_host" | "not_found" => DaemonControlError::NotFound(detail),
            "invalid_input" => DaemonControlError::InvalidInput(detail),
            "config" => DaemonControlError::Config(detail),
            "internal" => DaemonControlError::Internal(detail),
            _ => match api.body.kind {
                ErrorKind::Unavailable => DaemonControlError::Unavailable(detail),
                ErrorKind::Busy => DaemonControlError::Busy(detail),
                ErrorKind::Auth => DaemonControlError::Unauthorized(detail),
                ErrorKind::NotFound => DaemonControlError::NotFound(detail),
                ErrorKind::InvalidInput => DaemonControlError::InvalidInput(detail),
                ErrorKind::Config => DaemonControlError::Config(detail),
                ErrorKind::Protocol => DaemonControlError::ProtocolError(detail),
                ErrorKind::Internal => DaemonControlError::Internal(detail),
                _ => DaemonControlError::Internal(detail),
            },
        }
    }
}

/// Tag for an NDJSON event line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum StreamEventType {
    /// Event line.
    #[serde(rename = "event")]
    Event,
}

/// Tag for an NDJSON result line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum StreamResultType {
    /// Final result line.
    #[serde(rename = "result")]
    Result,
}

/// One NDJSON event line: `{"type":"event","record":<EventRecord>}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventStreamLine {
    /// Line type tag.
    #[serde(rename = "type")]
    pub line_type: StreamEventType,
    /// Event record.
    pub record: EventRecord,
}

/// One NDJSON final result line: `{"type":"result", ...envelope fields...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResultStreamLine<T> {
    /// Line type tag.
    #[serde(rename = "type")]
    pub line_type: StreamResultType,
    /// Envelope fields flattened alongside the type tag.
    #[serde(flatten)]
    pub envelope: Envelope<T>,
}

/// One line of a `--json-stream` operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StreamLine<T> {
    /// Event line.
    Event(Box<EventStreamLine>),
    /// Final result line.
    Result(ResultStreamLine<T>),
}

impl<T> StreamLine<T> {
    /// Builds an event line.
    pub fn event(record: EventRecord) -> Self {
        StreamLine::Event(Box::new(EventStreamLine {
            line_type: StreamEventType::Event,
            record,
        }))
    }

    /// Builds a final result line from an envelope.
    pub fn result(envelope: Envelope<T>) -> Self {
        StreamLine::Result(ResultStreamLine {
            line_type: StreamResultType::Result,
            envelope,
        })
    }
}

impl<T: Serialize> StreamLine<T> {
    /// Serializes one NDJSON line (without trailing newline).
    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::event::Event;
    use nod_domain::time::from_unix_secs;

    #[test]
    fn success_envelope_json_shape() {
        let envelope = Envelope::success("fleet_status", serde_json::json!({ "hosts": [] }));
        let value = serde_json::to_value(&envelope).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["ok"], true);
        assert_eq!(value["operation"], "fleet_status");
        assert!(value.get("data").is_some());
        assert!(value.get("error").is_none());
    }

    #[test]
    fn error_envelope_json_shape() {
        let envelope: Envelope<()> =
            Envelope::error("fleet_status", ApiError::invalid_input("bad scope"));
        let value = serde_json::to_value(&envelope).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["ok"], false);
        assert_eq!(value["operation"], "fleet_status");
        assert_eq!(value["error"]["kind"], "invalid_input");
        assert_eq!(value["error"]["code"], "invalid_input");
        assert_eq!(value["error"]["retryable"], false);
        assert!(value["error"].get("hint").is_some());
        assert!(value["error"].get("details").is_some());
    }

    #[test]
    fn envelope_round_trips() {
        let success: Envelope<u32> = Envelope::success("x", 7);
        let json = serde_json::to_string(&success).unwrap();
        assert_eq!(
            serde_json::from_str::<Envelope<u32>>(&json).unwrap(),
            success
        );

        let error: Envelope<u32> = Envelope::error("x", ApiError::not_found("gone"));
        let json = serde_json::to_string(&error).unwrap();
        assert_eq!(serde_json::from_str::<Envelope<u32>>(&json).unwrap(), error);
    }

    #[test]
    fn nod_error_mapping_and_retryable_flags() {
        let cases = [
            (
                NodError::evaluation("e"),
                ErrorKind::Evaluation,
                "evaluation",
                false,
            ),
            (
                NodError::deployment("d"),
                ErrorKind::Deployment,
                "deployment",
                false,
            ),
            (NodError::config("c"), ErrorKind::Config, "config", false),
            (
                NodError::health_check("h"),
                ErrorKind::HealthCheck,
                "health_check",
                true,
            ),
            (NodError::auth("a"), ErrorKind::Auth, "auth", false),
            (NodError::secret("s"), ErrorKind::Secret, "secret", false),
            (NodError::refused("r"), ErrorKind::Refused, "refused", false),
            (
                NodError::internal("i"),
                ErrorKind::Internal,
                "internal",
                false,
            ),
            (
                NodError::provider("p"),
                ErrorKind::Provider,
                "provider",
                false,
            ),
            (
                NodError::rate_limited("rl", Some(5)),
                ErrorKind::RateLimited,
                "rate_limited",
                true,
            ),
            (NodError::busy("b"), ErrorKind::Busy, "host.busy", true),
            (
                NodError::unavailable("u"),
                ErrorKind::Unavailable,
                "unavailable",
                true,
            ),
        ];
        for (error, kind, code, retryable) in cases {
            let api: ApiError = error.into();
            assert_eq!(api.body.kind, kind);
            assert_eq!(api.body.code, code);
            assert_eq!(api.body.retryable, retryable, "for {kind}");
        }
    }

    #[test]
    fn rate_limit_carries_retry_after_details() {
        let api: ApiError = NodError::rate_limited("slow down", Some(12)).into();
        assert_eq!(api.exit_code(), 1);
        assert_eq!(api.body.details.unwrap()["retry_after_secs"], 12);
    }

    #[test]
    fn exit_codes_follow_the_documented_table() {
        assert_eq!(ApiError::invalid_input("x").exit_code(), 2);
        assert_eq!(ApiError::config("x").exit_code(), 2);
        assert_eq!(ApiError::not_found("x").exit_code(), 2);
        assert_eq!(ApiError::refused("x").exit_code(), 3);
        assert_eq!(ApiError::unavailable("x").exit_code(), 4);
        assert_eq!(ApiError::busy("x").exit_code(), 4);
        assert_eq!(ApiError::protocol("x").exit_code(), 4);
        assert_eq!(ApiError::deployment("x").exit_code(), 1);
        assert_eq!(ApiError::provider("x").exit_code(), 1);
        assert_eq!(ApiError::from(NodError::auth("x")).exit_code(), 1);
        assert_eq!(
            ApiError::from(NodError::rate_limited("x", None)).exit_code(),
            1
        );
    }

    #[test]
    fn api_error_round_trips_to_daemon_control_error() {
        let cases = [
            (ApiError::paused("p"), DaemonControlError::Paused),
            (ApiError::draining("d"), DaemonControlError::Draining),
            (ApiError::starting("s"), DaemonControlError::Starting),
            (
                ApiError::version_mismatch("v"),
                DaemonControlError::VersionMismatch("v".to_string()),
            ),
            (
                ApiError::daemon_protocol_error("p"),
                DaemonControlError::ProtocolError("p".to_string()),
            ),
            (
                ApiError::daemon_unavailable("u"),
                DaemonControlError::Unavailable("u".to_string()),
            ),
            (
                ApiError::unauthorized("u"),
                DaemonControlError::Unauthorized("u".to_string()),
            ),
            (
                ApiError::not_found("n"),
                DaemonControlError::NotFound("n".to_string()),
            ),
            (
                ApiError::invalid_input("i"),
                DaemonControlError::InvalidInput("i".to_string()),
            ),
            (
                ApiError::config("c"),
                DaemonControlError::Config("c".to_string()),
            ),
            (
                ApiError::internal("i"),
                DaemonControlError::Internal("i".to_string()),
            ),
        ];
        for (api, expected) in cases {
            assert_eq!(DaemonControlError::from(api), expected);
        }
        let busy = ApiError::new(
            ErrorKind::Busy,
            "daemon.busy",
            "daemon is busy with sweep",
            true,
        )
        .with_details(serde_json::json!({ "activity": "sweep" }));
        assert_eq!(
            DaemonControlError::from(busy),
            DaemonControlError::BusyActivity("sweep".to_string())
        );
        let expired = ApiError::cursor_expired("gone")
            .with_details(serde_json::json!({ "earliest_cursor": "i:1" }));
        match DaemonControlError::from(expired) {
            DaemonControlError::CursorExpired { detail, details } => {
                assert_eq!(detail, "gone");
                assert_eq!(details.unwrap()["earliest_cursor"], "i:1");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn control_codes_map_to_documented_kinds_and_exit_codes() {
        let cases = [
            (
                ApiError::paused("paused"),
                ErrorKind::Refused,
                "daemon.paused",
                3,
                false,
            ),
            (
                ApiError::draining("draining"),
                ErrorKind::Refused,
                "daemon.draining",
                3,
                false,
            ),
            (
                ApiError::starting("starting"),
                ErrorKind::Unavailable,
                "daemon.starting",
                4,
                true,
            ),
            (
                ApiError::cursor_expired("expired"),
                ErrorKind::NotFound,
                "daemon.cursor_expired",
                2,
                false,
            ),
            (
                ApiError::subscription_lagged("lagged"),
                ErrorKind::Unavailable,
                "daemon.subscription_lagged",
                4,
                true,
            ),
            (
                ApiError::unauthorized("peer"),
                ErrorKind::Auth,
                "control.unauthorized",
                1,
                false,
            ),
            (
                ApiError::daemon_unavailable("down"),
                ErrorKind::Unavailable,
                "daemon.unavailable",
                4,
                true,
            ),
            (
                ApiError::daemon_busy("busy"),
                ErrorKind::Busy,
                "daemon.busy",
                4,
                true,
            ),
            (
                ApiError::version_mismatch("v"),
                ErrorKind::Protocol,
                "daemon.version_mismatch",
                4,
                false,
            ),
            (
                ApiError::daemon_protocol_error("bad"),
                ErrorKind::Protocol,
                "daemon.protocol_error",
                4,
                false,
            ),
            (
                ApiError::host_busy("lock"),
                ErrorKind::Busy,
                "host.busy",
                4,
                true,
            ),
            (
                ApiError::scope_required("need scope"),
                ErrorKind::InvalidInput,
                "scope.required",
                2,
                false,
            ),
            (
                ApiError::scope_unknown_host("missing"),
                ErrorKind::NotFound,
                "scope.unknown_host",
                2,
                false,
            ),
            (
                ApiError::read_only("read-only"),
                ErrorKind::Refused,
                "mcp.read_only",
                3,
                false,
            ),
        ];
        for (api, kind, code, exit, retryable) in cases {
            assert_eq!(api.body.kind, kind);
            assert_eq!(api.body.code, code);
            assert_eq!(api.exit_code(), exit);
            assert_eq!(api.body.retryable, retryable, "for {code}");
        }
    }

    #[test]
    fn daemon_control_errors_convert_to_stable_codes() {
        let cases = [
            (
                DaemonControlError::Paused,
                "daemon.paused",
                ErrorKind::Refused,
                3,
            ),
            (
                DaemonControlError::Draining,
                "daemon.draining",
                ErrorKind::Refused,
                3,
            ),
            (
                DaemonControlError::Starting,
                "daemon.starting",
                ErrorKind::Unavailable,
                4,
            ),
            (
                DaemonControlError::Busy("x".into()),
                "daemon.busy",
                ErrorKind::Busy,
                4,
            ),
            (
                DaemonControlError::Unavailable("x".into()),
                "daemon.unavailable",
                ErrorKind::Unavailable,
                4,
            ),
            (
                DaemonControlError::VersionMismatch("x".into()),
                "daemon.version_mismatch",
                ErrorKind::Protocol,
                4,
            ),
            (
                DaemonControlError::ProtocolError("x".into()),
                "daemon.protocol_error",
                ErrorKind::Protocol,
                4,
            ),
            (
                DaemonControlError::CursorExpired {
                    detail: "x".into(),
                    details: None,
                },
                "daemon.cursor_expired",
                ErrorKind::NotFound,
                2,
            ),
            (
                DaemonControlError::SubscriptionLagged,
                "daemon.subscription_lagged",
                ErrorKind::Unavailable,
                4,
            ),
            (
                DaemonControlError::Unauthorized("x".into()),
                "control.unauthorized",
                ErrorKind::Auth,
                1,
            ),
            (
                DaemonControlError::InvalidToken("x".into()),
                "auth.invalid_token",
                ErrorKind::Auth,
                1,
            ),
            (
                DaemonControlError::OwnerMismatch("x".into()),
                "auth.owner_mismatch",
                ErrorKind::Auth,
                1,
            ),
            (
                DaemonControlError::ApprovalInvalid {
                    detail: "x".into(),
                    reason: "used".into(),
                },
                "policy.approval_invalid",
                ErrorKind::Refused,
                3,
            ),
            (
                DaemonControlError::ApprovalRequired("x".into()),
                "policy.approval_required",
                ErrorKind::Refused,
                3,
            ),
            (
                DaemonControlError::AuditUnavailable("x".into()),
                "audit.unavailable",
                ErrorKind::Unavailable,
                4,
            ),
        ];
        for (error, code, kind, exit) in cases {
            let api: ApiError = error.into();
            assert_eq!(api.body.code, code);
            assert_eq!(api.body.kind, kind);
            assert_eq!(api.exit_code(), exit);
        }
    }

    #[test]
    fn stream_lines_have_the_documented_shape() {
        let record = EventRecord {
            instance_id: "instance".to_string(),
            seq: 1,
            at: from_unix_secs(1_700_000_000),
            event: Event::DaemonStopped {},
        };
        let event_line = StreamLine::<u32>::event(record);
        let value: Value = serde_json::from_str(&event_line.to_json_line().unwrap()).unwrap();
        assert_eq!(value["type"], "event");
        assert_eq!(value["record"]["seq"], 1);
        assert_eq!(value["record"]["event"]["type"], "daemon_stopped");

        let result_line: StreamLine<u32> = StreamLine::result(Envelope::success("x", 7));
        let value: Value = serde_json::from_str(&result_line.to_json_line().unwrap()).unwrap();
        assert_eq!(value["type"], "result");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["ok"], true);
        assert_eq!(value["operation"], "x");
        assert_eq!(value["data"], 7);

        let error_line: StreamLine<u32> =
            StreamLine::result(Envelope::error("x", ApiError::busy("later")));
        let value: Value = serde_json::from_str(&error_line.to_json_line().unwrap()).unwrap();
        assert_eq!(value["type"], "result");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "busy");
    }

    #[test]
    fn envelope_schema_requires_all_contract_fields() {
        let schema = serde_json::to_value(schemars::schema_for!(Envelope<u32>)).unwrap();
        let defs = schema["$defs"].as_object().unwrap();
        for (name, fields) in [
            (
                "SuccessEnvelope",
                vec!["schema_version", "ok", "operation", "data"],
            ),
            (
                "ErrorEnvelope",
                vec!["schema_version", "ok", "operation", "error"],
            ),
        ] {
            let required: Vec<&str> = defs[name]["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|value| value.as_str())
                .collect();
            for field in fields {
                assert!(required.contains(&field), "{name} must require {field}");
            }
        }
    }

    #[test]
    fn stream_line_schema_generates() {
        let schema = serde_json::to_value(schemars::schema_for!(StreamLine<u32>)).unwrap();
        assert_eq!(
            schema.get("$schema").and_then(Value::as_str),
            Some("https://json-schema.org/draft/2020-12/schema")
        );
    }

    #[test]
    fn stream_line_deserializes_both_variants() {
        let event_line = r#"{"type":"event","record":{"instance_id":"i","seq":1,"at":"2023-11-14T22:13:20Z","event":{"type":"daemon_stopped","data":{}}}}"#;
        let parsed: StreamLine<u32> = serde_json::from_str(event_line).unwrap();
        assert!(matches!(parsed, StreamLine::Event(_)));

        let result_line =
            r#"{"type":"result","schema_version":1,"ok":true,"operation":"x","data":7}"#;
        let parsed: StreamLine<u32> = serde_json::from_str(result_line).unwrap();
        assert!(matches!(parsed, StreamLine::Result(_)));
    }
    #[test]
    fn policy_and_plan_errors_map_to_refused_exit_three() {
        let cases = [
            (ApiError::policy_denied("denied"), "policy.denied", false, 3),
            (
                ApiError::policy_max_hosts("too many"),
                "policy.max_hosts",
                false,
                3,
            ),
            (
                ApiError::policy_approval_required("needs approval"),
                "policy.approval_required",
                false,
                3,
            ),
            (
                ApiError::policy_approval_invalid("bad approval", "self_approval"),
                "policy.approval_invalid",
                false,
                3,
            ),
            (
                ApiError::plan_required("needs plan"),
                "plan.required",
                false,
                3,
            ),
            (
                ApiError::plan_mismatch("changed"),
                "plan.mismatch",
                false,
                3,
            ),
            (
                ApiError::plan_unsupported("rollback"),
                "plan.unsupported",
                false,
                3,
            ),
        ];
        for (api, code, retryable, exit) in cases {
            assert_eq!(api.body.kind, ErrorKind::Refused, "for {code}");
            assert_eq!(api.body.code, code);
            assert_eq!(api.body.retryable, retryable, "for {code}");
            assert_eq!(api.exit_code(), exit, "for {code}");
        }
        let invalid = ApiError::policy_approval_invalid("bad", "self_approval");
        assert_eq!(
            invalid.body.details.unwrap()["reason"],
            Value::String("self_approval".into())
        );
    }

    #[test]
    fn window_closed_error_is_retryable_and_carries_next_open() {
        let next_open = from_unix_secs(1_700_000_000);
        let api = ApiError::policy_window_closed("closed", Some(next_open));
        assert_eq!(api.body.kind, ErrorKind::Refused);
        assert_eq!(api.body.code, "policy.window_closed");
        assert!(api.body.retryable);
        assert_eq!(api.exit_code(), 3);
        assert_eq!(
            api.body.details.unwrap()["next_open"],
            serde_json::to_value(next_open).unwrap()
        );
    }

    #[test]
    fn nod_policy_error_keeps_code_reason_retry_and_next_open() {
        let next_open = from_unix_secs(1_700_000_000);
        let api = ApiError::from(NodError::Policy {
            code: "policy.window_closed".into(),
            detail: "outside window".into(),
            retryable: true,
            reason: None,
            next_open: Some(next_open),
        });
        assert_eq!(api.body.kind, ErrorKind::Refused);
        assert_eq!(api.body.code, "policy.window_closed");
        assert!(api.body.retryable);
        assert_eq!(api.exit_code(), 3);
        assert_eq!(
            api.body.details.unwrap()["next_open"],
            serde_json::to_value(next_open).unwrap()
        );

        let invalid = ApiError::from(NodError::Policy {
            code: "policy.approval_invalid".into(),
            detail: "used".into(),
            retryable: false,
            reason: Some("used".into()),
            next_open: None,
        });
        assert_eq!(invalid.body.code, "policy.approval_invalid");
        assert_eq!(invalid.body.details.unwrap()["reason"], "used");
    }
    #[test]
    fn build_errors_map_stable_codes_and_exit_codes() {
        use nod_domain::build::BuildError;
        let cases = [
            (
                BuildError::GraphInvalid("bad graph".into()),
                ErrorKind::InvalidInput,
                2,
            ),
            (
                BuildError::PlanMismatch("wrong plan".into()),
                ErrorKind::Conflict,
                4,
            ),
            (
                BuildError::NotDistributable("ifd".into()),
                ErrorKind::Refused,
                3,
            ),
            (
                BuildError::PolicyDenied("denied".into()),
                ErrorKind::Refused,
                3,
            ),
            (
                BuildError::BuilderUntrusted("peer".into()),
                ErrorKind::Auth,
                1,
            ),
            (BuildError::Timeout("slow".into()), ErrorKind::Timeout, 4),
        ];
        for (error, kind, exit) in cases {
            let code = error.code().to_string();
            let api: ApiError = NodError::build(error).into();
            assert_eq!(api.body.code, code);
            assert_eq!(api.body.kind, kind);
            assert_eq!(api.exit_code(), exit);
        }
    }
    #[test]
    fn config_layer_codes_map_to_documented_kinds_and_exits() {
        let cases = [
            ("config.feature_disabled", ErrorKind::Config, 2, false),
            ("config.unsupported_surface", ErrorKind::Refused, 3, false),
            ("config.invalid_path", ErrorKind::InvalidInput, 2, false),
            ("config.option_not_found", ErrorKind::NotFound, 2, false),
            ("config.ambiguous_option", ErrorKind::InvalidInput, 2, false),
            ("config.system_not_found", ErrorKind::NotFound, 2, false),
            ("config.no_systems", ErrorKind::NotFound, 2, false),
            ("config.base_unavailable", ErrorKind::Config, 2, false),
            ("config.base_equal", ErrorKind::Config, 2, false),
            ("config.lock_unusable", ErrorKind::Config, 2, false),
            ("config.query_unsupported", ErrorKind::Capability, 4, false),
            ("config.impure", ErrorKind::Refused, 3, false),
            ("config.ifd_unavailable", ErrorKind::Capability, 4, false),
            (
                "config.evaluator_incompatible",
                ErrorKind::Capability,
                4,
                false,
            ),
            ("config.evaluation_timeout", ErrorKind::Timeout, 4, true),
            ("config.evaluation_failed", ErrorKind::Evaluation, 1, false),
            (
                "config.secret_redaction_failed",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.invalid_result", ErrorKind::Internal, 1, false),
            ("config.anchor_missing", ErrorKind::Refused, 3, false),
            ("config.loader_unrecognized", ErrorKind::Refused, 3, false),
            ("config.intent_invalid", ErrorKind::InvalidInput, 2, false),
            ("config.intent_not_found", ErrorKind::NotFound, 2, false),
            ("config.duplicate_claim", ErrorKind::InvalidInput, 2, false),
            ("config.op_mismatch", ErrorKind::InvalidInput, 2, false),
            (
                "config.value_kind_unsupported",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.value_type_mismatch",
                ErrorKind::InvalidInput,
                2,
                false,
            ),
            ("config.locked_by_hand", ErrorKind::Refused, 3, false),
            ("config.shadowed_by_hand", ErrorKind::Refused, 3, false),
            ("config.reserved_path", ErrorKind::Refused, 3, false),
            ("config.secret_value_refused", ErrorKind::Refused, 3, false),
            ("config.intent_dirty", ErrorKind::Refused, 3, false),
            ("config.intents_ignored", ErrorKind::Config, 2, false),
            ("config.layout_unsupported", ErrorKind::Refused, 3, false),
            ("config.repository_unsupported", ErrorKind::Config, 2, false),
            (
                "config.concurrent_modification",
                ErrorKind::Conflict,
                4,
                true,
            ),
            ("config.workspace_locked", ErrorKind::Busy, 4, true),
            ("config.write_failed", ErrorKind::Internal, 1, false),
            ("config.restore_failed", ErrorKind::Internal, 1, false),
            ("config.commit_failed", ErrorKind::Internal, 1, false),
            ("config.signing_failed", ErrorKind::Internal, 1, false),
            ("config.branch_invalid", ErrorKind::InvalidInput, 2, false),
            ("config.git_identity_missing", ErrorKind::Config, 2, false),
            ("config.anchor_incomplete", ErrorKind::Refused, 3, false),
            ("config.head_detached", ErrorKind::Refused, 3, false),
            ("config.branch_exists", ErrorKind::Refused, 3, false),
            ("config.commit_tree_mismatch", ErrorKind::Refused, 3, false),
            ("config.evidence_missing", ErrorKind::Refused, 3, false),
            ("config.undo_unsupported", ErrorKind::Refused, 3, false),
            ("config.undo_conflict", ErrorKind::Refused, 3, false),
            ("config.layout_frozen", ErrorKind::Refused, 3, false),
            (
                "config.snapshot_element_absent",
                ErrorKind::NotFound,
                2,
                false,
            ),
            ("config.selector_empty", ErrorKind::NotFound, 2, false),
            (
                "config.refresh_not_applicable",
                ErrorKind::InvalidInput,
                2,
                false,
            ),
            ("config.package_not_found", ErrorKind::NotFound, 2, false),
            (
                "config.loader_upgrade_required",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.freeze_ack_required", ErrorKind::Refused, 3, false),
            (
                "config.snapshot_base_diverges",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.snapshot_unrepresentable",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.selector_circular", ErrorKind::Refused, 3, false),
            ("config.module_not_imported", ErrorKind::Refused, 3, false),
            (
                "config.module_graph_unavailable",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.package_unavailable", ErrorKind::Refused, 3, false),
            (
                "config.adopt_collection_unsupported",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.adopt_priority_unsupported",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.adopt_not_hand_owned", ErrorKind::Refused, 3, false),
            (
                "config.adopt_value_unrepresentable",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.adopt_value_diverges", ErrorKind::Refused, 3, false),
            ("config.patch_path_refused", ErrorKind::Refused, 3, false),
            ("config.patch_invalid", ErrorKind::InvalidInput, 2, false),
            ("config.patch_does_not_apply", ErrorKind::Refused, 3, false),
            (
                "config.release_no_hand_definition",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.detach_no_hand_definition",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.apply_gate_dirty_checkout",
                ErrorKind::Refused,
                3,
                false,
            ),
            ("config.apply_gate_missing", ErrorKind::Refused, 3, false),
            ("config.apply_gate_stale", ErrorKind::Refused, 3, false),
            (
                "config.apply_gate_drv_mismatch",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.apply_gate_target_unknown",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.apply_gate_base_mismatch",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.apply_gate_path_unsupported",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.gate_base_not_ancestor",
                ErrorKind::Refused,
                3,
                false,
            ),
            (
                "config.gate_base_invalid",
                ErrorKind::InvalidInput,
                2,
                false,
            ),
            (
                "config.selector_inventory_unavailable",
                ErrorKind::Capability,
                4,
                true,
            ),
            ("config.head_moved", ErrorKind::Conflict, 4, true),
        ];
        for (code, kind, exit, retryable) in cases {
            let api: ApiError = NodError::config_layer(code, "detail").into();
            assert_eq!(api.body.code, code);
            assert_eq!(api.body.kind, kind, "kind for {code}");
            assert_eq!(api.exit_code(), exit, "exit for {code}");
            assert_eq!(api.body.retryable, retryable, "retryable for {code}");
        }
    }

    #[test]
    fn evaluation_error_carries_readable_message_setting_and_bounded_raw_detail() {
        let raw = format!(
            "error: Failed assertions:\n- nod.deviceProfile.containers.app.health.http requires a published TCP port or network = \"host\"\n{}tail-marker",
            "x".repeat(20 * 1024)
        );
        let api: ApiError = NodError::evaluation(raw).into();
        assert_eq!(api.body.kind, ErrorKind::Evaluation);
        assert_eq!(
            api.body.setting.as_deref(),
            Some("nod.deviceProfile.containers.app.health.http")
        );
        assert!(api
            .body
            .message
            .contains("requires a published TCP port or network"));
        assert!(!api.body.message.contains("tail-marker"));
        let detail = api.body.raw_detail.as_deref().expect("raw detail");
        assert!(detail.len() <= nod_domain::nix_diagnostics::RAW_DETAIL_LIMIT);
        assert!(detail.ends_with("tail-marker"));

        let json = serde_json::to_value(&api.body).unwrap();
        assert_eq!(
            json["setting"],
            "nod.deviceProfile.containers.app.health.http"
        );
        assert!(json["raw_detail"]
            .as_str()
            .unwrap()
            .ends_with("tail-marker"));
    }

    #[test]
    fn non_evaluation_errors_do_not_attach_raw_detail() {
        let api: ApiError = NodError::config("bad setting").into();
        assert!(api.body.setting.is_none());
        assert!(api.body.raw_detail.is_none());
    }
}
