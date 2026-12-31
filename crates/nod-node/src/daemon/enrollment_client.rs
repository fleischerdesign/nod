//! Background remote-enrollment client for screenless devices (ADR-092,
//! remote-enrollment spec section 5).
//!
//! Loads the schema-version-1 token file, persists the frozen display
//! code/label/request flow, performs one-exchange enrollment requests over the
//! existing pinned node protocol, applies the retryable/terminal error split,
//! writes the secret-free console/journal/status output and records the active
//! identity state locally.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};

use nod_application::audit::AuditService;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::enrollment::{
    DisplayCode, DisplayLabel, EnrollmentError, EnrollmentRequestV1, EnrollmentResponseStatus,
    EnrollmentResponseV1, EnrollmentTokenV1, TokenKind, DEVICE_REQUEST_WINDOW_SECS,
};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::host::NodePeer;
use nod_domain::identity::{
    EnrolledNode, EnrollmentStatus, IdentityError, NodeId, NodeKeypair, Signature,
};
use nod_domain::node_config::{EnrollmentConfig, NodeConfig};
use nod_domain::ports::events::EventSink;
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::time::Timestamp;
use nod_domain::trust::Principal;
use nod_infrastructure::crypto::random_nonce;
use nod_infrastructure::identity_store::load_remote_enrollment_token;
use nod_infrastructure::node_protocol::IrohRemoteNodePort;

/// Pending poll delay cap in seconds.
pub const PENDING_POLL_CAP_SECS: u64 = 30;
/// Minimum interval between fresh display-code generations in seconds.
pub const DISPLAY_CODE_MIN_INTERVAL_SECS: i64 = 10;
/// Pending-state file schema version.
pub const ENROLLMENT_PENDING_SCHEMA_VERSION: u32 = 1;
/// Status-state file schema version.
pub const ENROLLMENT_STATUS_SCHEMA_VERSION: u32 = 1;
/// Default console targets for the human-readable enrollment line.
pub const DEFAULT_CONSOLE_PATHS: &[&str] = &["/dev/console", "/dev/ttyS0", "/dev/tty1"];

const STATUS_POLL_INTERVAL_MS: u64 = 250;

/// Frozen device-side pending enrollment flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentPendingState {
    /// Schema version (must be 1).
    pub schema_version: u32,
    /// Token id this flow belongs to.
    pub token_id: String,
    /// This device's node id.
    pub node_id: NodeId,
    /// Pinned coordinator node id.
    pub coordinator_node_id: NodeId,
    /// Six-character recognition code.
    pub display_code: DisplayCode,
    /// Human-readable display label.
    pub display_label: DisplayLabel,
    /// Claimed/bound request hostname.
    pub hostname: String,
    /// Label map sent with every retry.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// When the display code was generated.
    pub code_generated_at: Timestamp,
    /// Local time of the first attempt for this flow.
    pub local_first_attempt_at: Timestamp,
    /// Coordinator first-seen time, once a pending response arrived.
    #[serde(default)]
    pub first_seen_at: Option<Timestamp>,
    /// Coordinator pending expiry, once a pending response arrived.
    #[serde(default)]
    pub pending_expires_at: Option<Timestamp>,
    /// Last retryable/terminal error code observed for this flow.
    #[serde(default)]
    pub last_error_code: Option<String>,
}

/// Secret-free device enrollment status file (`<state>/enrollment-status.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentStatusFile {
    /// Schema version (must be 1).
    pub schema_version: u32,
    /// Local state (`pending`, `active`, `failed:<code>`).
    pub state: String,
    /// Display code, when a pending flow is active.
    #[serde(default)]
    pub code: Option<String>,
    /// Human display label.
    pub label: String,
    /// Device node id (hex).
    pub node_id: String,
    /// Coordinator node id (hex).
    pub coordinator_node_id: String,
    /// Pending expiry, when pending.
    #[serde(default)]
    pub pending_expires_at: Option<Timestamp>,
    /// Last error code, when failing or retrying.
    #[serde(default)]
    pub last_error_code: Option<String>,
}

/// One exchange outcome from the background worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentStep {
    /// Device is pending operator acceptance; poll again after the delay.
    Pending {
        /// Seconds before the next poll.
        delay_secs: u64,
    },
    /// Retryable failure; retry after the delay.
    Retry {
        /// Seconds before the next attempt.
        delay_secs: u64,
    },
    /// Device is active locally.
    Active,
    /// Terminal failure recorded; idle until reload or token file change.
    Failed,
    /// Worker is idle (for example already active).
    Idle,
}

/// Transport abstraction for one enrollment exchange.
#[async_trait]
pub trait EnrollmentExchange: Send + Sync {
    /// Performs one enrollment request against `peer`.
    async fn exchange(
        &self,
        peer: &NodePeer,
        request: EnrollmentRequestV1,
    ) -> Result<EnrollmentResponseV1, NodError>;
}

#[async_trait]
impl EnrollmentExchange for IrohRemoteNodePort {
    async fn exchange(
        &self,
        peer: &NodePeer,
        request: EnrollmentRequestV1,
    ) -> Result<EnrollmentResponseV1, NodError> {
        self.exchange_enrollment(peer, request).await
    }
}

/// Error class used by the device retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentErrorClass {
    /// Retry with backoff (pending flow stays).
    Retryable,
    /// Clear pending flow, record failed state and idle.
    Terminal,
}

/// Classifies an enrollment error per the device policy (section 5/A9).
pub fn classify_enrollment_error(error: &NodError) -> EnrollmentErrorClass {
    match error {
        NodError::Enrollment(
            EnrollmentError::Busy
            | EnrollmentError::RateLimited
            | EnrollmentError::PendingLimit
            | EnrollmentError::Storage
            | EnrollmentError::TokenNotYetValid,
        ) => EnrollmentErrorClass::Retryable,
        NodError::Enrollment(_) => EnrollmentErrorClass::Terminal,
        NodError::Transport { .. }
        | NodError::Timeout { .. }
        | NodError::Unavailable { .. }
        | NodError::Unauthorized { .. }
        | NodError::RateLimited { .. }
        | NodError::Busy { .. } => EnrollmentErrorClass::Retryable,
        NodError::Capability { code, .. } if code == "capability.version_mismatch" => {
            EnrollmentErrorClass::Terminal
        }
        _ => EnrollmentErrorClass::Terminal,
    }
}

/// Stable error code used in status files/events for one device-side error.
pub fn enrollment_status_error_code(error: &NodError) -> String {
    match error {
        NodError::Enrollment(error) => error.code().to_string(),
        NodError::Capability { code, .. } => code.clone(),
        NodError::Transport { code, .. } => code.clone(),
        NodError::RateLimited { .. } => EnrollmentError::RateLimited.code().to_string(),
        NodError::Busy { .. } => EnrollmentError::Busy.code().to_string(),
        NodError::Unauthorized { .. } => "auth".to_string(),
        NodError::Unavailable { .. } => "unavailable".to_string(),
        NodError::Timeout { .. } => "timeout".to_string(),
        NodError::Config { detail } if detail.contains("enrollment token load error") => {
            EnrollmentError::InvalidToken.code().to_string()
        }
        NodError::Conflict { .. } => "conflict".to_string(),
        _ => EnrollmentError::InvalidState.code().to_string(),
    }
}

/// Pending poll delay (`min(retry_interval * 2^n, 30)` seconds).
pub fn pending_poll_delay_secs(retry_interval_secs: u64, pending_responses: u32) -> u64 {
    let exponent = pending_responses.min(20);
    let base = retry_interval_secs.saturating_mul(1u64 << exponent);
    base.clamp(1, PENDING_POLL_CAP_SECS)
}

/// Exponential retry backoff with bounded ±10% jitter.
pub fn retry_backoff_secs(config: &EnrollmentConfig, attempt: u32, jitter_bytes: [u8; 2]) -> u64 {
    let exponent = attempt.min(20);
    let base = config
        .retry_interval_secs
        .saturating_mul(1u64 << exponent)
        .min(config.max_backoff_secs)
        .max(1);
    let unit = f64::from(u16::from_be_bytes(jitter_bytes)) / f64::from(u16::MAX);
    let factor = 0.9 + unit * 0.2;
    let jittered = (base as f64 * factor).round() as u64;
    jittered.clamp(
        config.retry_interval_secs.max(1),
        config.max_backoff_secs.max(1),
    )
}

fn rate_limit_hint(error: &NodError) -> Option<u64> {
    match error {
        NodError::RateLimited {
            retry_after_secs, ..
        } => *retry_after_secs,
        _ => None,
    }
}

fn default_random_bytes(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len.max(16));
    while out.len() < len {
        out.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    out.truncate(len);
    out
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    let metadata = fs::metadata(path)?;
    if metadata.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_atomic_file(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if mode == 0o600 {
        ensure_private_dir(parent)?;
    } else {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("enrollment");
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn escape_label(label: &str) -> String {
    label.replace('\\', "\\\\").replace('"', "\\\"")
}

fn format_rfc3339(timestamp: Option<Timestamp>) -> String {
    timestamp
        .map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "-".to_string())
}

impl EnrollmentStatusFile {
    /// Human-readable console/journal line for this state.
    pub fn console_line(&self) -> String {
        let code = self.code.as_deref().unwrap_or("-");
        let short_node: String = self.node_id.chars().take(12).collect();
        format!(
            "nod-enroll: state={} code={} label=\"{}\" node={} expires={}",
            self.state,
            code,
            escape_label(&self.label),
            short_node,
            format_rfc3339(self.pending_expires_at)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TokenFileMeta {
    dev: u64,
    ino: u64,
    mtime_secs: i64,
    mtime_nanos: i64,
    len: u64,
}

fn token_file_meta(path: &Path) -> Option<TokenFileMeta> {
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(TokenFileMeta {
        dev: metadata.dev(),
        ino: metadata.ino(),
        mtime_secs: metadata.mtime(),
        mtime_nanos: metadata.mtime_nsec(),
        len: metadata.len(),
    })
}

fn load_pending_state(path: &Path) -> Option<EnrollmentPendingState> {
    let raw = fs::read(path).ok()?;
    let state: EnrollmentPendingState = serde_json::from_slice(&raw).ok()?;
    if state.schema_version != ENROLLMENT_PENDING_SCHEMA_VERSION {
        return None;
    }
    Some(state)
}

fn remove_file_if_exists(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, "cannot remove enrollment pending file"),
    }
}

/// Device-side remote-enrollment background worker.
pub struct EnrollmentClient {
    state_dir: PathBuf,
    node_config: NodeConfig,
    keypair: Arc<NodeKeypair>,
    hostname: String,
    identity_store: Arc<dyn IdentityStateStorePort>,
    exchange: Arc<dyn EnrollmentExchange>,
    audit: Option<Arc<AuditService>>,
    events: Option<Arc<dyn EventSink>>,
    console_paths: Vec<PathBuf>,
    random_bytes: Arc<dyn Fn(usize) -> Vec<u8> + Send + Sync>,
    reload: Arc<Notify>,
    cached_token: Option<EnrollmentTokenV1>,
    token_load_attempted: bool,
    token_load_meta: Option<TokenFileMeta>,
    pending_polls: u32,
    retry_attempts: u32,
    last_code_generated_at: Option<Timestamp>,
    last_status: Option<EnrollmentStatusFile>,
    idle_after: Option<EnrollmentStep>,
}

impl EnrollmentClient {
    /// Builds a worker for the configured state directory and node identity.
    pub fn new(
        state_dir: impl Into<PathBuf>,
        node_config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        identity_store: Arc<dyn IdentityStateStorePort>,
        exchange: Arc<dyn EnrollmentExchange>,
    ) -> Self {
        let hostname = hostname::get()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|_| "node".to_string());
        Self {
            state_dir: state_dir.into(),
            node_config,
            keypair,
            hostname,
            identity_store,
            exchange,
            audit: None,
            events: None,
            console_paths: DEFAULT_CONSOLE_PATHS.iter().map(PathBuf::from).collect(),
            random_bytes: Arc::new(default_random_bytes),
            reload: Arc::new(Notify::new()),
            cached_token: None,
            token_load_attempted: false,
            token_load_meta: None,
            pending_polls: 0,
            retry_attempts: 0,
            last_code_generated_at: None,
            last_status: None,
            idle_after: None,
        }
    }

    /// Overrides the OS hostname used for unbound requests and the default
    /// display label.
    pub fn with_hostname(mut self, hostname: impl Into<String>) -> Self {
        self.hostname = hostname.into();
        self
    }

    /// Binds the daemon event sink for `enrollment_local_state` events.
    pub fn with_event_sink(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    /// Binds the daemon audit service for the active enrollment entry.
    pub fn with_audit_service(mut self, audit: Option<Arc<AuditService>>) -> Self {
        self.audit = audit;
        self
    }

    /// Overrides console output paths (tests use a temp file).
    pub fn with_console_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.console_paths = paths;
        self
    }

    /// Overrides the randomness source used for display codes and jitter.
    pub fn with_random_source(
        mut self,
        random: impl Fn(usize) -> Vec<u8> + Send + Sync + 'static,
    ) -> Self {
        self.random_bytes = Arc::new(random);
        self
    }

    /// Handle that wakes an idle worker on daemon reload.
    pub fn reload_handle(&self) -> Arc<Notify> {
        self.reload.clone()
    }

    fn random_vec(&self, len: usize) -> Vec<u8> {
        (self.random_bytes)(len)
    }

    fn pending_path(&self) -> PathBuf {
        self.state_dir
            .join("private")
            .join("enrollment-pending.json")
    }

    fn status_path(&self) -> PathBuf {
        self.state_dir.join("enrollment-status.json")
    }

    fn default_label(&self) -> String {
        let raw = self
            .node_config
            .enrollment
            .display_label
            .clone()
            .unwrap_or_else(|| self.hostname.clone());
        let sanitized: String = raw
            .chars()
            .filter(|character| !character.is_control())
            .take(64)
            .collect();
        let trimmed = sanitized.trim();
        if trimmed.is_empty() {
            "node".to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn default_display_label(&self) -> DisplayLabel {
        let label = self.default_label();
        DisplayLabel::parse(&label).unwrap_or_else(|_| {
            DisplayLabel::parse("node").expect("static fallback label is valid")
        })
    }

    fn coordinator_pin(&self) -> Result<NodeId, NodError> {
        self.node_config
            .enrollment
            .pinned_coordinator_id()?
            .ok_or_else(|| {
                NodError::config(
                    "remote enrollment requires enrollment.coordinator_node_id or enrollment.trust_anchor",
                )
            })
    }

    fn generate_display_code(&self) -> Result<DisplayCode, NodError> {
        let bytes = self.random_vec(2048);
        let mut index = 0usize;
        DisplayCode::from_random(&mut || {
            let value = bytes.get(index).copied().unwrap_or(0);
            index = index.saturating_add(1);
            value
        })
        .map_err(NodError::enrollment)
    }

    fn build_pending_state(
        &mut self,
        token: &EnrollmentTokenV1,
        coordinator_id: NodeId,
        now: Timestamp,
    ) -> Result<EnrollmentPendingState, NodError> {
        let code = self.generate_display_code()?;
        let label = self.default_display_label();
        let hostname = token
            .host_binding
            .clone()
            .unwrap_or_else(|| self.hostname.clone());
        let hostname = hostname.trim().to_string();
        let hostname = if hostname.is_empty() {
            format!("node-{}", &self.keypair.node_id().to_hex()[..12])
        } else {
            hostname
        };
        self.last_code_generated_at = Some(now);
        Ok(EnrollmentPendingState {
            schema_version: ENROLLMENT_PENDING_SCHEMA_VERSION,
            token_id: token.token_id.clone(),
            node_id: self.keypair.node_id(),
            coordinator_node_id: coordinator_id,
            display_code: code,
            display_label: label,
            hostname,
            labels: self.node_config.labels.clone(),
            code_generated_at: now,
            local_first_attempt_at: now,
            first_seen_at: None,
            pending_expires_at: None,
            last_error_code: None,
        })
    }

    fn write_pending_state(&self, state: &EnrollmentPendingState) -> Result<(), NodError> {
        let raw = serde_json::to_vec_pretty(state).map_err(|error| {
            NodError::internal(format!(
                "cannot serialize enrollment pending state: {error}"
            ))
        })?;
        write_atomic_file(&self.pending_path(), &raw, 0o600).map_err(|error| {
            NodError::internal(format!("cannot write enrollment pending state: {error}"))
        })
    }

    fn write_status_file(&self, status: &EnrollmentStatusFile) -> Result<(), NodError> {
        let raw = serde_json::to_vec_pretty(status).map_err(|error| {
            NodError::internal(format!("cannot serialize enrollment status: {error}"))
        })?;
        write_atomic_file(&self.status_path(), &raw, 0o644)
            .map_err(|error| NodError::internal(format!("cannot write enrollment status: {error}")))
    }

    async fn emit_status(
        &mut self,
        status: EnrollmentStatusFile,
        token_id: Option<String>,
        hostname: String,
        display_code: Option<String>,
        display_label: String,
        first_seen_at: Option<Timestamp>,
    ) -> Result<bool, NodError> {
        self.write_status_file(&status)?;
        if self.last_status.as_ref() == Some(&status) {
            return Ok(false);
        }
        self.last_status = Some(status.clone());
        let line = status.console_line();
        for path in &self.console_paths {
            if let Ok(mut file) = OpenOptions::new().write(true).create(false).open(path) {
                let _ = writeln!(file, "{line}");
                let _ = file.flush();
            }
        }
        tracing::info!("{line}");
        if let Some(sink) = &self.events {
            sink.emit(Event::EnrollmentLocalState {
                state: status.state.clone(),
                token_id,
                node_id: status.node_id.clone(),
                coordinator_node_id: status.coordinator_node_id.clone(),
                hostname,
                display_code,
                display_label,
                first_seen_at,
                pending_expires_at: status.pending_expires_at,
                last_error_code: status.last_error_code.clone(),
            });
        }
        Ok(true)
    }

    fn pending_status(
        &self,
        flow: &EnrollmentPendingState,
        last_error_code: Option<String>,
    ) -> EnrollmentStatusFile {
        EnrollmentStatusFile {
            schema_version: ENROLLMENT_STATUS_SCHEMA_VERSION,
            state: "pending".to_string(),
            code: Some(flow.display_code.as_str().to_string()),
            label: flow.display_label.as_str().to_string(),
            node_id: self.keypair.node_id().to_hex(),
            coordinator_node_id: flow.coordinator_node_id.to_hex(),
            pending_expires_at: flow.pending_expires_at,
            last_error_code,
        }
    }

    async fn emit_pending(
        &mut self,
        flow: &EnrollmentPendingState,
        effective_hostname: &str,
    ) -> Result<(), NodError> {
        let status = self.pending_status(flow, flow.last_error_code.clone());
        self.emit_status(
            status,
            Some(flow.token_id.clone()),
            effective_hostname.to_string(),
            Some(flow.display_code.as_str().to_string()),
            flow.display_label.as_str().to_string(),
            flow.first_seen_at,
        )
        .await?;
        Ok(())
    }

    async fn fail_terminal(
        &mut self,
        error: &NodError,
        token: Option<&EnrollmentTokenV1>,
        pending: Option<&EnrollmentPendingState>,
        coordinator_id: Option<NodeId>,
        now: Timestamp,
    ) -> Result<EnrollmentStep, NodError> {
        let code = enrollment_status_error_code(error);
        remove_file_if_exists(&self.pending_path());
        let label = pending
            .map(|flow| flow.display_label.as_str().to_string())
            .unwrap_or_else(|| self.default_label());
        let coordinator = pending
            .map(|flow| flow.coordinator_node_id)
            .or(coordinator_id)
            .or_else(|| token.map(|token| token.coordinator_node_id))
            .ok_or_else(|| NodError::config("remote enrollment requires a pinned coordinator"))?;
        let hostname = pending
            .map(|flow| flow.hostname.clone())
            .unwrap_or_else(|| self.hostname.clone());
        let token_id = pending
            .map(|flow| flow.token_id.clone())
            .or_else(|| token.map(|token| token.token_id.clone()));
        let status = EnrollmentStatusFile {
            schema_version: ENROLLMENT_STATUS_SCHEMA_VERSION,
            state: format!("failed:{code}"),
            code: None,
            label: label.clone(),
            node_id: self.keypair.node_id().to_hex(),
            coordinator_node_id: coordinator.to_hex(),
            pending_expires_at: None,
            last_error_code: Some(code.clone()),
        };
        tracing::warn!(error = %error, code = %code, "enrollment stopped with terminal error");
        self.emit_status(
            status,
            token_id,
            hostname,
            None,
            label,
            pending.and_then(|flow| flow.first_seen_at),
        )
        .await?;
        self.pending_polls = 0;
        self.retry_attempts = 0;
        self.idle_after = Some(EnrollmentStep::Failed);
        let _ = now;
        Ok(EnrollmentStep::Failed)
    }

    async fn handle_retryable_error(
        &mut self,
        error: &NodError,
        pending: Option<EnrollmentPendingState>,
        now: Timestamp,
    ) -> Result<EnrollmentStep, NodError> {
        let code = enrollment_status_error_code(error);
        let delay_secs = if let Some(hint) = rate_limit_hint(error) {
            hint.max(1)
        } else {
            let bytes = self.random_vec(2);
            let jitter = [
                bytes.first().copied().unwrap_or(0),
                bytes.get(1).copied().unwrap_or(0),
            ];
            retry_backoff_secs(&self.node_config.enrollment, self.retry_attempts, jitter)
        };
        self.retry_attempts = self.retry_attempts.saturating_add(1);
        if let Some(mut flow) = pending {
            flow.last_error_code = Some(code.clone());
            self.write_pending_state(&flow)?;
            let status = self.pending_status(&flow, Some(code));
            let hostname = flow.hostname.clone();
            let token_id = flow.token_id.clone();
            let code_text = flow.display_code.as_str().to_string();
            let label = flow.display_label.as_str().to_string();
            let first_seen = flow.first_seen_at;
            let _ = now;
            self.emit_status(
                status,
                Some(token_id),
                hostname,
                Some(code_text),
                label,
                first_seen,
            )
            .await?;
        }
        Ok(EnrollmentStep::Retry { delay_secs })
    }

    fn verify_token_locally(
        &self,
        token: &EnrollmentTokenV1,
        coordinator_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        token
            .verify_signature(&coordinator_id)
            .map_err(NodError::enrollment)?;
        if let Some(tenant) = &self.node_config.trust.tenant {
            if tenant != &token.tenant {
                return Err(NodError::enrollment(EnrollmentError::WrongTenant));
            }
        }
        if let Some(domain) = &self.node_config.trust.trust_domain {
            if domain != &token.trust_domain {
                return Err(NodError::enrollment(EnrollmentError::WrongTrustDomain));
            }
        }
        token.verify_time(now).map_err(NodError::enrollment)?;
        Ok(())
    }

    fn build_request(
        &self,
        token: &EnrollmentTokenV1,
        flow: &EnrollmentPendingState,
        now: Timestamp,
    ) -> Result<EnrollmentRequestV1, NodError> {
        let nonce = random_nonce()?;
        let expires_at = now + chrono::Duration::seconds(DEVICE_REQUEST_WINDOW_SECS as i64);
        let mut request = EnrollmentRequestV1 {
            schema_version: 1,
            token: token.clone(),
            node_id: self.keypair.node_id(),
            hostname: flow.hostname.clone(),
            labels: flow.labels.clone(),
            display_code: flow.display_code.clone(),
            display_label: flow.display_label.clone(),
            tenant: token.tenant.clone(),
            trust_domain: token.trust_domain.clone(),
            nonce,
            issued_at: now,
            expires_at,
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(&self.keypair).map_err(NodError::enrollment)?;
        Ok(request)
    }

    async fn exchange(
        &self,
        coordinator_id: NodeId,
        request: &EnrollmentRequestV1,
    ) -> Result<EnrollmentResponseV1, NodError> {
        let mut last_error: Option<NodError> = None;
        for address in &self.node_config.enrollment.coordinator_addresses {
            let peer = NodePeer {
                host: "coordinator".to_string(),
                node_id: Some(coordinator_id),
                endpoint: Some(address.clone()),
                expected_capabilities: Vec::new(),
            };
            match self.exchange.exchange(&peer, request.clone()).await {
                Ok(response) => return Ok(response),
                Err(error)
                    if matches!(
                        error,
                        NodError::Transport { .. }
                            | NodError::Timeout { .. }
                            | NodError::Unavailable { .. }
                            | NodError::Unauthorized { .. }
                    ) =>
                {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            NodError::config("remote enrollment requires at least one coordinator address")
        }))
    }

    fn verify_response(
        &self,
        response: &EnrollmentResponseV1,
        request: &EnrollmentRequestV1,
        token: &EnrollmentTokenV1,
        flow: &EnrollmentPendingState,
        coordinator_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        response
            .verify(&coordinator_id, now)
            .map_err(NodError::enrollment)?;
        if response.node_id != self.keypair.node_id()
            || response.token_id != token.token_id
            || response.nonce != request.nonce
            || response.tenant != token.tenant
            || response.trust_domain != token.trust_domain
            || response.replaces_node_id != token.replaces_node_id
        {
            return Err(NodError::enrollment(EnrollmentError::RequestMismatch));
        }
        match response.status {
            EnrollmentResponseStatus::Pending => {
                let expected_hostname = if token.kind == TokenKind::Batch {
                    format!("node-{}", &self.keypair.node_id().to_hex()[..12])
                } else {
                    flow.hostname.clone()
                };
                if response.hostname != expected_hostname
                    || response.pending_expires_at.is_none()
                    || response.enrolled_at.is_some()
                {
                    return Err(NodError::enrollment(EnrollmentError::RequestMismatch));
                }
            }
            EnrollmentResponseStatus::Active => {
                if response.enrolled_at.is_none() || response.pending_expires_at.is_some() {
                    return Err(NodError::enrollment(EnrollmentError::RequestMismatch));
                }
                if token.kind == TokenKind::SingleDevice {
                    let expected = token
                        .host_binding
                        .as_deref()
                        .unwrap_or(request.hostname.as_str());
                    if response.hostname != expected {
                        return Err(NodError::enrollment(EnrollmentError::RequestMismatch));
                    }
                }
            }
        }
        Ok(())
    }

    fn persist_active_identity(
        &self,
        flow: &EnrollmentPendingState,
        token: &EnrollmentTokenV1,
        hostname: &str,
        enrolled_at: Timestamp,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let node_id = self.keypair.node_id();
        let mut state = self
            .identity_store
            .load()
            .map_err(|_| NodError::enrollment(EnrollmentError::Storage))?;
        let existing = state.enrollment.nodes.get(&node_id).cloned();
        let preserved_enrolled_at = match &existing {
            Some(existing) => match existing.status {
                EnrollmentStatus::Revoked | EnrollmentStatus::Decommissioned => {
                    return Err(NodError::enrollment(EnrollmentError::KeyRevoked))
                }
                EnrollmentStatus::Active => existing.enrolled_at,
            },
            None => enrolled_at,
        };
        if let Some(existing) = &existing {
            if existing.hostname != hostname {
                if state.enrollment.hostnames.get(&existing.hostname) == Some(&node_id) {
                    state.enrollment.hostnames.remove(&existing.hostname);
                }
                if state
                    .trust
                    .nodes
                    .get(&existing.hostname)
                    .is_some_and(|key| key.active == node_id)
                {
                    state.trust.nodes.remove(&existing.hostname);
                }
            }
        }
        state.enrollment.nodes.insert(
            node_id,
            EnrolledNode {
                node_id,
                hostname: hostname.to_string(),
                tenant: token.tenant.clone(),
                trust_domain: token.trust_domain.clone(),
                labels: flow.labels.clone(),
                enrolled_at: preserved_enrolled_at,
                status: EnrollmentStatus::Active,
                revoked_at: None,
            },
        );
        state.enrollment.hostnames.retain(|_, id| *id != node_id);
        state
            .enrollment
            .hostnames
            .insert(hostname.to_string(), node_id);
        state
            .trust
            .register_enrolled(hostname, node_id, now)
            .map_err(|error| match error {
                IdentityError::KeyRevoked => NodError::enrollment(EnrollmentError::KeyRevoked),
                IdentityError::HostnameConflict(_) => {
                    NodError::enrollment(EnrollmentError::HostnameConflict)
                }
                _ => NodError::enrollment(EnrollmentError::Storage),
            })?;
        self.identity_store
            .save(&state)
            .map_err(|_| NodError::enrollment(EnrollmentError::Storage))
    }

    async fn record_active_audit(
        &self,
        flow: &EnrollmentPendingState,
        token: &EnrollmentTokenV1,
        hostname: &str,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let node_id = self.keypair.node_id();
        let principal = Principal::node(node_id, self.node_config.trust.tenant.clone());
        let entry = AuditEntry::new(
            hostname.to_string(),
            AuditOperation::identity(),
            "completed",
        )
        .with_detail(format!(
            "node enrolled node_id={} token_id={}",
            node_id.to_hex(),
            token.token_id
        ))
        .with_actor_chain(vec![principal.clone()]);
        let _ = flow;
        if let Err(error) = audit.record_principal(Some(&principal), entry).await {
            tracing::warn!(%error, "failed to record device enrollment audit entry");
        }
    }

    async fn finish_active(
        &mut self,
        flow: &EnrollmentPendingState,
        token: &EnrollmentTokenV1,
        response: &EnrollmentResponseV1,
        now: Timestamp,
    ) -> Result<EnrollmentStep, NodError> {
        let hostname = response.hostname.clone();
        let enrolled_at = response.enrolled_at.unwrap_or(now);
        if let Err(error) = self.persist_active_identity(flow, token, &hostname, enrolled_at, now) {
            if classify_enrollment_error(&error) == EnrollmentErrorClass::Retryable {
                return self
                    .handle_retryable_error(&error, Some(flow.clone()), now)
                    .await;
            }
            return self
                .fail_terminal(
                    &error,
                    Some(token),
                    Some(flow),
                    Some(response.coordinator_node_id),
                    now,
                )
                .await;
        }
        remove_file_if_exists(&self.pending_path());
        let label = flow.display_label.as_str().to_string();
        let status = EnrollmentStatusFile {
            schema_version: ENROLLMENT_STATUS_SCHEMA_VERSION,
            state: "active".to_string(),
            code: None,
            label: label.clone(),
            node_id: self.keypair.node_id().to_hex(),
            coordinator_node_id: response.coordinator_node_id.to_hex(),
            pending_expires_at: None,
            last_error_code: None,
        };
        self.emit_status(
            status,
            Some(flow.token_id.clone()),
            hostname.clone(),
            None,
            label,
            Some(flow.first_seen_at.unwrap_or(response.first_seen_at)),
        )
        .await?;
        self.record_active_audit(flow, token, &hostname).await;
        self.pending_polls = 0;
        self.retry_attempts = 0;
        self.idle_after = Some(EnrollmentStep::Active);
        Ok(EnrollmentStep::Active)
    }

    /// Runs one step at the supplied time without sleeping. Used by the run
    /// loop and deterministic tests.
    pub async fn run_once(&mut self, now: Timestamp) -> Result<EnrollmentStep, NodError> {
        let Some(token_file) = self.node_config.enrollment.token_file.clone() else {
            let error = NodError::config("enrollment.remote requires enrollment.token_file");
            return self
                .fail_terminal(&error, None, None, self.coordinator_pin().ok(), now)
                .await;
        };
        let coordinator_id = match self.coordinator_pin() {
            Ok(id) => id,
            Err(error) => {
                return self.fail_terminal(&error, None, None, None, now).await;
            }
        };
        let meta = token_file_meta(&token_file);
        if !self.token_load_attempted || meta != self.token_load_meta {
            self.token_load_attempted = true;
            self.token_load_meta = meta;
            self.cached_token = None;
            self.pending_polls = 0;
            self.retry_attempts = 0;
            self.idle_after = None;
            match load_remote_enrollment_token(&token_file) {
                Ok(token) => self.cached_token = Some(token),
                Err(error) => {
                    return self
                        .fail_terminal(&error, None, None, Some(coordinator_id), now)
                        .await;
                }
            }
        } else if let Some(step) = self.idle_after {
            return Ok(step);
        }
        let Some(token) = self.cached_token.clone() else {
            return Ok(EnrollmentStep::Idle);
        };
        if let Err(error) = self.verify_token_locally(&token, coordinator_id, now) {
            if classify_enrollment_error(&error) == EnrollmentErrorClass::Retryable {
                return self.handle_retryable_error(&error, None, now).await;
            }
            return self
                .fail_terminal(&error, Some(&token), None, Some(coordinator_id), now)
                .await;
        }

        let pending_path = self.pending_path();
        let existing = load_pending_state(&pending_path);
        let mut flow = match existing.clone() {
            Some(flow)
                if flow.token_id == token.token_id
                    && flow.node_id == self.keypair.node_id()
                    && flow.coordinator_node_id == coordinator_id =>
            {
                if let Some(expires_at) = flow.pending_expires_at {
                    if now >= expires_at {
                        let error = NodError::enrollment(EnrollmentError::PendingExpired);
                        return self
                            .fail_terminal(
                                &error,
                                Some(&token),
                                Some(&flow),
                                Some(coordinator_id),
                                now,
                            )
                            .await;
                    }
                }
                flow
            }
            Some(old_flow) => {
                let last_generated = self
                    .last_code_generated_at
                    .unwrap_or(old_flow.code_generated_at);
                let elapsed = now.signed_duration_since(last_generated).num_seconds();
                if elapsed < DISPLAY_CODE_MIN_INTERVAL_SECS {
                    let remaining = (DISPLAY_CODE_MIN_INTERVAL_SECS - elapsed).max(1) as u64;
                    return Ok(EnrollmentStep::Retry {
                        delay_secs: remaining,
                    });
                }
                self.build_pending_state(&token, coordinator_id, now)?
            }
            None => {
                if let Some(last_generated) = self.last_code_generated_at {
                    let elapsed = now.signed_duration_since(last_generated).num_seconds();
                    if elapsed < DISPLAY_CODE_MIN_INTERVAL_SECS {
                        let remaining = (DISPLAY_CODE_MIN_INTERVAL_SECS - elapsed).max(1) as u64;
                        return Ok(EnrollmentStep::Retry {
                            delay_secs: remaining,
                        });
                    }
                }
                self.build_pending_state(&token, coordinator_id, now)?
            }
        };
        if existing.as_ref() != Some(&flow) {
            self.write_pending_state(&flow)?;
        }
        if self.last_code_generated_at.is_none() {
            self.last_code_generated_at = Some(flow.code_generated_at);
        }

        let request = match self.build_request(&token, &flow, now) {
            Ok(request) => request,
            Err(error) => {
                return self
                    .fail_terminal(&error, Some(&token), Some(&flow), Some(coordinator_id), now)
                    .await;
            }
        };
        match self.exchange(coordinator_id, &request).await {
            Ok(response) => {
                if let Err(error) =
                    self.verify_response(&response, &request, &token, &flow, coordinator_id, now)
                {
                    let class = classify_enrollment_error(&error);
                    if class == EnrollmentErrorClass::Retryable {
                        return self.handle_retryable_error(&error, Some(flow), now).await;
                    }
                    return self
                        .fail_terminal(&error, Some(&token), Some(&flow), Some(coordinator_id), now)
                        .await;
                }
                match response.status {
                    EnrollmentResponseStatus::Pending => {
                        flow.first_seen_at = Some(response.first_seen_at);
                        flow.pending_expires_at = response.pending_expires_at;
                        flow.last_error_code = None;
                        self.write_pending_state(&flow)?;
                        let delay_secs = pending_poll_delay_secs(
                            self.node_config.enrollment.retry_interval_secs,
                            self.pending_polls,
                        );
                        self.pending_polls = self.pending_polls.saturating_add(1);
                        self.retry_attempts = 0;
                        self.emit_pending(&flow, &response.hostname).await?;
                        Ok(EnrollmentStep::Pending { delay_secs })
                    }
                    EnrollmentResponseStatus::Active => {
                        self.finish_active(&flow, &token, &response, now).await
                    }
                }
            }
            Err(error) => {
                if classify_enrollment_error(&error) == EnrollmentErrorClass::Retryable {
                    self.handle_retryable_error(&error, Some(flow), now).await
                } else {
                    self.fail_terminal(&error, Some(&token), Some(&flow), Some(coordinator_id), now)
                        .await
                }
            }
        }
    }

    async fn wait_for_token_change(&mut self, shutdown: &mut watch::Receiver<bool>) -> bool {
        loop {
            if *shutdown.borrow() {
                return false;
            }
            let token_file = self.node_config.enrollment.token_file.clone();
            let changed = token_file
                .as_ref()
                .is_some_and(|path| token_file_meta(path) != self.token_load_meta);
            if changed {
                self.token_load_attempted = false;
                self.cached_token = None;
                self.pending_polls = 0;
                self.retry_attempts = 0;
                self.idle_after = None;
                return true;
            }
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return false;
                    }
                }
                _ = self.reload.notified() => {
                    self.token_load_attempted = false;
                    self.cached_token = None;
                    self.pending_polls = 0;
                    self.retry_attempts = 0;
                    self.idle_after = None;
                    return true;
                }
                _ = tokio::time::sleep(Duration::from_millis(STATUS_POLL_INTERVAL_MS)) => {}
            }
        }
    }

    async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
        if *shutdown.borrow() {
            return false;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                !(changed.is_err() || *shutdown.borrow())
            }
            _ = tokio::time::sleep(delay) => !*shutdown.borrow(),
        }
    }

    /// Runs the background worker until daemon shutdown.
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }
            let step = match self.run_once(nod_domain::time::now()).await {
                Ok(step) => step,
                Err(error) => {
                    tracing::warn!(%error, "enrollment client step failed");
                    let bytes = self.random_vec(2);
                    let delay = retry_backoff_secs(
                        &self.node_config.enrollment,
                        self.retry_attempts,
                        [
                            bytes.first().copied().unwrap_or(0),
                            bytes.get(1).copied().unwrap_or(0),
                        ],
                    );
                    self.retry_attempts = self.retry_attempts.saturating_add(1);
                    EnrollmentStep::Retry { delay_secs: delay }
                }
            };
            let keep_running = match step {
                EnrollmentStep::Pending { delay_secs } | EnrollmentStep::Retry { delay_secs } => {
                    Self::sleep_or_shutdown(Duration::from_secs(delay_secs.max(1)), &mut shutdown)
                        .await
                }
                EnrollmentStep::Active | EnrollmentStep::Failed | EnrollmentStep::Idle => {
                    self.wait_for_token_change(&mut shutdown).await
                }
            };
            if !keep_running {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use nod_domain::identity::{NodeKeypair, Nonce};
    use nod_domain::ports::events::EventSink;
    use nod_domain::ports::identity::IdentityStateStorePort;
    use nod_domain::time::from_unix_secs;
    use nod_infrastructure::identity_store::FileIdentityStateStore;

    const BASE_SECS: u64 = 1_700_000_000;

    fn base() -> Timestamp {
        from_unix_secs(BASE_SECS)
    }

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<Event>>,
    }

    impl EventSink for RecordingSink {
        fn emit(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    type ExchangeHandler =
        Box<dyn Fn(&EnrollmentRequestV1) -> Result<EnrollmentResponseV1, NodError> + Send + Sync>;

    struct RecordingExchange {
        handler: ExchangeHandler,
        requests: Mutex<Vec<EnrollmentRequestV1>>,
    }

    #[async_trait]
    impl EnrollmentExchange for RecordingExchange {
        async fn exchange(
            &self,
            _peer: &NodePeer,
            request: EnrollmentRequestV1,
        ) -> Result<EnrollmentResponseV1, NodError> {
            self.requests.lock().unwrap().push(request.clone());
            (self.handler)(&request)
        }
    }

    fn test_token(
        coordinator: &NodeKeypair,
        token_id: &str,
        kind: TokenKind,
        host_binding: Option<&str>,
        max_uses: u32,
        nonce_byte: u8,
    ) -> EnrollmentTokenV1 {
        let mut token = EnrollmentTokenV1 {
            schema_version: 1,
            token_id: token_id.to_string(),
            kind,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            coordinator_node_id: coordinator.node_id(),
            issued_by: "user:alice".into(),
            issued_at: base(),
            expires_at: from_unix_secs(BASE_SECS + 86_400),
            max_uses,
            host_binding: host_binding.map(str::to_string),
            replaces_node_id: None,
            nonce: Nonce::from_bytes([nonce_byte; 32]),
            signature: Signature::from_bytes([0; 64]),
        };
        token.sign(coordinator).unwrap();
        token
    }

    fn response_for(
        coordinator: &NodeKeypair,
        request: &EnrollmentRequestV1,
        status: EnrollmentResponseStatus,
        hostname: &str,
        first_seen: Timestamp,
        now: Timestamp,
    ) -> EnrollmentResponseV1 {
        let mut response = EnrollmentResponseV1 {
            schema_version: 1,
            token_id: request.token.token_id.clone(),
            node_id: request.node_id,
            coordinator_node_id: coordinator.node_id(),
            tenant: request.token.tenant.clone(),
            trust_domain: request.token.trust_domain.clone(),
            status,
            hostname: hostname.to_string(),
            replaces_node_id: request.token.replaces_node_id,
            first_seen_at: first_seen,
            enrolled_at: (status == EnrollmentResponseStatus::Active).then_some(now),
            pending_expires_at: (status == EnrollmentResponseStatus::Pending)
                .then(|| now + chrono::Duration::seconds(3_600)),
            issued_at: now,
            expires_at: now + chrono::Duration::seconds(3_600),
            nonce: request.nonce,
            signature: Signature::from_bytes([0; 64]),
        };
        response.sign(coordinator).unwrap();
        response
    }

    struct Fixture {
        dir: tempfile::TempDir,
        coordinator: Arc<NodeKeypair>,
        device: Arc<NodeKeypair>,
        token_path: PathBuf,
        console_path: PathBuf,
        status_path: PathBuf,
        pending_path: PathBuf,
        events: Arc<RecordingSink>,
        identity_store: Arc<FileIdentityStateStore>,
        exchange: Arc<RecordingExchange>,
    }

    impl Fixture {
        fn new(
            handler: impl Fn(&EnrollmentRequestV1) -> Result<EnrollmentResponseV1, NodError>
                + Send
                + Sync
                + 'static,
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let state_dir = dir.path().join("state");
            fs::create_dir_all(&state_dir).unwrap();
            let console_path = dir.path().join("console.log");
            fs::write(&console_path, b"").unwrap();
            let token_path = dir.path().join("enrollment.token");
            let coordinator = Arc::new(NodeKeypair::from_secret_bytes([211; 32]));
            let device = Arc::new(NodeKeypair::from_secret_bytes([212; 32]));
            let identity_store = Arc::new(FileIdentityStateStore::for_state(&state_dir));
            let exchange = Arc::new(RecordingExchange {
                handler: Box::new(handler),
                requests: Mutex::new(Vec::new()),
            });
            Self {
                dir,
                coordinator,
                device,
                token_path,
                console_path,
                status_path: state_dir.join("enrollment-status.json"),
                pending_path: state_dir.join("private").join("enrollment-pending.json"),
                events: Arc::new(RecordingSink::default()),
                identity_store,
                exchange,
            }
        }

        fn state_dir(&self) -> PathBuf {
            self.dir.path().join("state")
        }

        fn write_token(&self, token: &EnrollmentTokenV1) {
            let raw = serde_json::to_vec(token).unwrap();
            fs::write(&self.token_path, raw).unwrap();
        }

        fn replace_token(&self, token: &EnrollmentTokenV1) {
            let raw = serde_json::to_vec(token).unwrap();
            let temp = self
                .dir
                .path()
                .join(format!("token.tmp-{}", uuid::Uuid::new_v4()));
            fs::write(&temp, raw).unwrap();
            fs::rename(&temp, &self.token_path).unwrap();
        }

        fn node_config(&self) -> NodeConfig {
            let mut config = NodeConfig::default();
            config.trust.tenant = Some("acme".into());
            config.trust.trust_domain = Some("default".into());
            config.enrollment.remote = true;
            config.enrollment.token_file = Some(self.token_path.clone());
            config.enrollment.coordinator_node_id = Some(self.coordinator.node_id().to_hex());
            config.enrollment.coordinator_addresses = vec!["nod-iroh:v1:ticket".into()];
            config.enrollment.display_label = Some("Device One".into());
            config.enrollment.retry_interval_secs = 1;
            config.enrollment.max_backoff_secs = 4;
            config.labels.insert("region".into(), "eu".into());
            config
        }

        fn worker(&self) -> EnrollmentClient {
            EnrollmentClient::new(
                self.state_dir(),
                self.node_config(),
                self.device.clone(),
                self.identity_store.clone(),
                self.exchange.clone(),
            )
            .with_hostname("device-os")
            .with_event_sink(self.events.clone())
            .with_console_paths(vec![self.console_path.clone()])
        }

        fn requests(&self) -> Vec<EnrollmentRequestV1> {
            self.exchange.requests.lock().unwrap().clone()
        }

        fn status(&self) -> EnrollmentStatusFile {
            serde_json::from_slice(&fs::read(&self.status_path).unwrap()).unwrap()
        }

        fn pending(&self) -> Option<EnrollmentPendingState> {
            load_pending_state(&self.pending_path)
        }

        fn console(&self) -> String {
            fs::read_to_string(&self.console_path).unwrap()
        }
    }

    fn device_file_mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn single_device_activates_once_and_persists_active_identity() {
        let fixture = Fixture::new(|request| {
            Ok(response_for(
                &NodeKeypair::from_secret_bytes([211; 32]),
                request,
                EnrollmentResponseStatus::Active,
                "device-1",
                base(),
                base(),
            ))
        });
        let token = test_token(
            &fixture.coordinator,
            "a0000000000000000000000000000001",
            TokenKind::SingleDevice,
            Some("device-1"),
            1,
            1,
        );
        fixture.write_token(&token);
        let mut worker = fixture.worker();
        assert_eq!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Active
        );

        let status = fixture.status();
        assert_eq!(status.state, "active");
        assert!(status.code.is_none());
        assert_eq!(status.label, "Device One");
        assert_eq!(status.node_id, fixture.device.node_id().to_hex());
        assert_eq!(
            status.coordinator_node_id,
            fixture.coordinator.node_id().to_hex()
        );
        assert!(status.pending_expires_at.is_none());
        assert_eq!(device_file_mode(&fixture.status_path), 0o644);
        assert!(!fixture.pending_path.exists());
        let console = fixture.console();
        assert!(
            console.contains(&format!(
                "nod-enroll: state=active code=- label=\"Device One\" node={} expires=-",
                &fixture.device.node_id().to_hex()[..12]
            )),
            "{console}"
        );
        assert!(!console.contains(&token.signature.to_hex()));

        let state = fixture.identity_store.load().unwrap();
        let record = state.enrollment.node(&fixture.device.node_id()).unwrap();
        assert_eq!(record.status, EnrollmentStatus::Active);
        assert_eq!(record.hostname, "device-1");
        assert_eq!(record.labels.get("region").map(String::as_str), Some("eu"));
        assert_eq!(
            state.enrollment.hostnames.get("device-1"),
            Some(&fixture.device.node_id())
        );
        assert!(state.enrollment.used_tokens.is_empty());
        assert_eq!(
            state.trust.nodes.get("device-1").map(|node| node.active),
            Some(fixture.device.node_id())
        );
        assert!(state.trust.anchors.is_empty());

        let requests = fixture.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].hostname, "device-1");
        assert_eq!(requests[0].display_label.as_str(), "Device One");
        assert_eq!(requests[0].display_code.as_str().len(), 6);
        requests[0].verify_signature().unwrap();

        let events = fixture.events.events.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        let value = serde_json::to_string(&events[0]).unwrap();
        assert!(value.contains("enrollment_local_state"));
        assert!(value.contains(&fixture.device.node_id().to_hex()));
        assert!(!value.contains(&token.signature.to_hex()));
        assert!(!value.contains(&token.nonce.to_hex()));

        // Already active: no new request or duplicate state event until the
        // token file changes.
        assert_eq!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Active
        );
        assert_eq!(fixture.requests().len(), 1);
        assert_eq!(fixture.events.events.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn batch_pending_flow_reuses_code_and_backs_off() {
        let fixture = Fixture::new(|request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            Ok(response_for(
                &coordinator,
                request,
                EnrollmentResponseStatus::Pending,
                &format!("node-{}", &request.node_id.to_hex()[..12]),
                base(),
                base(),
            ))
        });
        let token = test_token(
            &fixture.coordinator,
            "b0000000000000000000000000000002",
            TokenKind::Batch,
            None,
            2,
            2,
        );
        fixture.write_token(&token);
        let mut worker = fixture.worker();
        assert_eq!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Pending { delay_secs: 1 }
        );
        let pending = fixture.pending().unwrap();
        assert_eq!(pending.schema_version, 1);
        assert_eq!(pending.token_id, token.token_id);
        assert_eq!(pending.hostname, "device-os");
        assert_eq!(pending.first_seen_at, Some(base()));
        assert_eq!(
            pending.pending_expires_at,
            Some(from_unix_secs(BASE_SECS + 3_600))
        );
        assert_eq!(device_file_mode(&fixture.pending_path), 0o600);
        assert_eq!(
            device_file_mode(fixture.pending_path.parent().unwrap()),
            0o700
        );
        let status = fixture.status();
        assert_eq!(status.state, "pending");
        assert_eq!(status.code.as_deref(), Some(pending.display_code.as_str()));
        assert_eq!(status.label, "Device One");
        let console = fixture.console();
        assert!(console.contains(&format!(
            "nod-enroll: state=pending code={} label=\"Device One\" node={} expires=2023-11-14T23:13:20Z",
            pending.display_code.as_str(),
            &fixture.device.node_id().to_hex()[..12]
        )), "{console}");

        let first = fixture.requests().pop().unwrap();
        // Same code/label/hostname/labels on poll with a fresh nonce.
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(1))
                .await
                .unwrap(),
            EnrollmentStep::Pending { delay_secs: 2 }
        );
        let requests = fixture.requests();
        assert_eq!(requests.len(), 2);
        let second = requests[1].clone();
        assert_eq!(second.display_code, first.display_code);
        assert_eq!(second.display_label, first.display_label);
        assert_eq!(second.hostname, first.hostname);
        assert_eq!(second.labels, first.labels);
        assert_ne!(second.nonce, first.nonce);
        assert_eq!(
            fixture.pending().unwrap().display_code,
            pending.display_code
        );

        // Third pending response backs off toward the cap (4 with interval 1).
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(3))
                .await
                .unwrap(),
            EnrollmentStep::Pending { delay_secs: 4 }
        );
        assert!(fixture.pending().is_some());
    }

    #[tokio::test]
    async fn pending_device_becomes_active_after_operator_acceptance() {
        let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accepted_clone = accepted.clone();
        let fixture = Fixture::new(move |request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            if accepted_clone.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(response_for(
                    &coordinator,
                    request,
                    EnrollmentResponseStatus::Active,
                    "accepted-name",
                    base(),
                    base(),
                ))
            } else {
                Ok(response_for(
                    &coordinator,
                    request,
                    EnrollmentResponseStatus::Pending,
                    &format!("node-{}", &request.node_id.to_hex()[..12]),
                    base(),
                    base(),
                ))
            }
        });
        let token = test_token(
            &fixture.coordinator,
            "c0000000000000000000000000000003",
            TokenKind::Batch,
            None,
            2,
            3,
        );
        fixture.write_token(&token);
        let mut worker = fixture.worker();
        assert!(matches!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Pending { delay_secs: 1 }
        ));
        accepted.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(1))
                .await
                .unwrap(),
            EnrollmentStep::Active
        );
        assert!(!fixture.pending_path.exists());
        let status = fixture.status();
        assert_eq!(status.state, "active");
        assert!(status.code.is_none());
        let state = fixture.identity_store.load().unwrap();
        let record = state.enrollment.node(&fixture.device.node_id()).unwrap();
        assert_eq!(record.hostname, "accepted-name");
        assert_eq!(
            state.enrollment.hostnames.get("accepted-name"),
            Some(&fixture.device.node_id())
        );
        assert_eq!(
            state
                .trust
                .nodes
                .get("accepted-name")
                .map(|node| node.active),
            Some(fixture.device.node_id())
        );
        assert!(state.enrollment.used_tokens.is_empty());
        let events = fixture.events.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            Event::EnrollmentLocalState { state, display_code: Some(_), .. } if state == "pending"
        ));
        assert!(matches!(
            &events[1],
            Event::EnrollmentLocalState { state, .. } if state == "active"
        ));
    }

    #[test]
    fn retry_and_terminal_classification_matches_the_contract() {
        for error in [
            NodError::enrollment(EnrollmentError::Busy),
            NodError::enrollment(EnrollmentError::RateLimited),
            NodError::enrollment(EnrollmentError::PendingLimit),
            NodError::enrollment(EnrollmentError::Storage),
            NodError::enrollment(EnrollmentError::TokenNotYetValid),
            NodError::transport("transport.unavailable", "down"),
            NodError::unauthorized("handshake"),
            NodError::rate_limited("slow", Some(7)),
        ] {
            assert_eq!(
                classify_enrollment_error(&error),
                EnrollmentErrorClass::Retryable,
                "{error:?}"
            );
        }
        for error in [
            NodError::enrollment(EnrollmentError::PendingRejected),
            NodError::enrollment(EnrollmentError::PendingExpired),
            NodError::enrollment(EnrollmentError::TokenExpired),
            NodError::enrollment(EnrollmentError::TokenRevoked),
            NodError::enrollment(EnrollmentError::TokenUnknown),
            NodError::enrollment(EnrollmentError::TokenExhausted),
            NodError::enrollment(EnrollmentError::KeyRevoked),
            NodError::enrollment(EnrollmentError::WrongTenant),
            NodError::enrollment(EnrollmentError::WrongTrustDomain),
            NodError::enrollment(EnrollmentError::InvalidToken),
            NodError::enrollment(EnrollmentError::RequestMismatch),
            NodError::enrollment(EnrollmentError::ReEnrollmentRequired),
            NodError::enrollment(EnrollmentError::ReEnrollmentTarget),
            NodError::enrollment(EnrollmentError::ReEnrollmentMismatch),
            NodError::enrollment(EnrollmentError::HostnameConflict),
            NodError::enrollment(EnrollmentError::DuplicateNode),
            NodError::enrollment(EnrollmentError::PendingConflict),
            NodError::enrollment(EnrollmentError::SessionLimited),
            NodError::capability("capability.version_mismatch", "old peer"),
        ] {
            assert_eq!(
                classify_enrollment_error(&error),
                EnrollmentErrorClass::Terminal,
                "{error:?}"
            );
        }
    }

    #[test]
    fn pending_poll_cap_and_backoff_bounds_hold() {
        assert_eq!(pending_poll_delay_secs(5, 0), 5);
        assert_eq!(pending_poll_delay_secs(5, 1), 10);
        assert_eq!(pending_poll_delay_secs(5, 2), 20);
        assert_eq!(pending_poll_delay_secs(5, 3), 30);
        assert_eq!(pending_poll_delay_secs(5, 20), 30);
        let mut config = EnrollmentConfig {
            retry_interval_secs: 5,
            max_backoff_secs: 30,
            ..Default::default()
        };
        config.remote = true;
        for attempt in 0..8 {
            for bytes in [[0, 0], [0x80, 0], [0xff, 0xff]] {
                let delay = retry_backoff_secs(&config, attempt, bytes);
                assert!((5..=30).contains(&delay), "attempt {attempt}: {delay}");
            }
        }
    }

    #[tokio::test]
    async fn retryable_errors_keep_pending_and_honor_rate_limit_hint() {
        let mode = Arc::new(Mutex::new(0u8));
        let mode_clone = mode.clone();
        let fixture = Fixture::new(move |request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            let current = *mode_clone.lock().unwrap();
            match current {
                0 => Err(NodError::rate_limited("rate limited", Some(7))),
                1 => Err(NodError::enrollment(EnrollmentError::Busy)),
                _ => Ok(response_for(
                    &coordinator,
                    request,
                    EnrollmentResponseStatus::Active,
                    "device-1",
                    base(),
                    base(),
                )),
            }
        });
        let token = test_token(
            &fixture.coordinator,
            "d0000000000000000000000000000004",
            TokenKind::SingleDevice,
            Some("device-1"),
            1,
            4,
        );
        fixture.write_token(&token);
        let mut worker = fixture.worker();
        assert_eq!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Retry { delay_secs: 7 }
        );
        let pending = fixture.pending().unwrap();
        assert_eq!(
            pending.last_error_code.as_deref(),
            Some("enrollment.rate_limited")
        );
        let status = fixture.status();
        assert_eq!(status.state, "pending");
        assert_eq!(
            status.last_error_code.as_deref(),
            Some("enrollment.rate_limited")
        );
        assert!(fixture.pending_path.exists());

        *mode.lock().unwrap() = 1;
        let step = worker
            .run_once(base() + chrono::Duration::seconds(7))
            .await
            .unwrap();
        match step {
            EnrollmentStep::Retry { delay_secs } => {
                assert!((1..=4).contains(&delay_secs), "{delay_secs}");
            }
            other => panic!("expected retry, got {other:?}"),
        }
        assert_eq!(
            fixture.pending().unwrap().last_error_code.as_deref(),
            Some("enrollment.busy")
        );

        *mode.lock().unwrap() = 2;
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(20))
                .await
                .unwrap(),
            EnrollmentStep::Active
        );
        assert!(!fixture.pending_path.exists());
        assert_eq!(fixture.status().state, "active");
    }

    #[tokio::test]
    async fn terminal_error_clears_pending_and_idles_until_token_file_changes() {
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_clone = fail.clone();
        let fixture = Fixture::new(move |request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            if fail_clone.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(NodError::enrollment(EnrollmentError::PendingRejected));
            }
            match request.token.kind {
                TokenKind::SingleDevice => Ok(response_for(
                    &coordinator,
                    request,
                    EnrollmentResponseStatus::Active,
                    request
                        .token
                        .host_binding
                        .as_deref()
                        .unwrap_or(request.hostname.as_str()),
                    base(),
                    base(),
                )),
                TokenKind::Batch => Ok(response_for(
                    &coordinator,
                    request,
                    EnrollmentResponseStatus::Pending,
                    &format!("node-{}", &request.node_id.to_hex()[..12]),
                    base(),
                    base(),
                )),
            }
        });
        let first_token = test_token(
            &fixture.coordinator,
            "e0000000000000000000000000000005",
            TokenKind::Batch,
            None,
            2,
            5,
        );
        fixture.write_token(&first_token);
        let mut worker = fixture.worker();
        assert!(matches!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Pending { .. }
        ));
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(1))
                .await
                .unwrap(),
            EnrollmentStep::Failed
        );
        assert!(!fixture.pending_path.exists());
        let status = fixture.status();
        assert_eq!(status.state, "failed:enrollment.pending_rejected");
        assert!(status.code.is_none());
        assert_eq!(
            status.last_error_code.as_deref(),
            Some("enrollment.pending_rejected")
        );
        let console = fixture.console();
        assert!(console.contains(&format!(
            "nod-enroll: state=failed:enrollment.pending_rejected code=- label=\"Device One\" node={} expires=-",
            &fixture.device.node_id().to_hex()[..12]
        )), "{console}");
        let request_count = fixture.requests().len();
        // Unchanged metadata: idle, no new exchange.
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(2))
                .await
                .unwrap(),
            EnrollmentStep::Failed
        );
        assert_eq!(fixture.requests().len(), request_count);

        // Replace the token file with a new single-device token; metadata
        // change wakes the worker and activates with the new token.
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let replacement = test_token(
            &fixture.coordinator,
            "f0000000000000000000000000000006",
            TokenKind::SingleDevice,
            Some("device-reloaded"),
            1,
            6,
        );
        fixture.replace_token(&replacement);
        let step = worker
            .run_once(base() + chrono::Duration::seconds(11))
            .await
            .unwrap();
        assert_eq!(step, EnrollmentStep::Active);
        assert_eq!(
            fixture.requests().last().unwrap().token.token_id,
            replacement.token_id
        );
        assert_eq!(fixture.status().state, "active");
    }

    #[tokio::test]
    async fn expired_pending_flow_fails_locally() {
        let fixture = Fixture::new(|request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            Ok(response_for(
                &coordinator,
                request,
                EnrollmentResponseStatus::Pending,
                &format!("node-{}", &request.node_id.to_hex()[..12]),
                base(),
                base(),
            ))
        });
        let token = test_token(
            &fixture.coordinator,
            "10000000000000000000000000000007",
            TokenKind::Batch,
            None,
            2,
            7,
        );
        fixture.write_token(&token);
        let mut worker = fixture.worker();
        assert!(matches!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Pending { .. }
        ));
        // Pending expiry is base + 3600.
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(3_601))
                .await
                .unwrap(),
            EnrollmentStep::Failed
        );
        assert!(!fixture.pending_path.exists());
        assert_eq!(fixture.status().state, "failed:enrollment.pending_expired");
        let request_count = fixture.requests().len();
        // Same metadata stays idle.
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(3_602))
                .await
                .unwrap(),
            EnrollmentStep::Failed
        );
        assert_eq!(fixture.requests().len(), request_count);
    }

    #[tokio::test]
    async fn mismatched_response_is_rejected_without_activating() {
        let fixture = Fixture::new(|request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            let mut response = response_for(
                &coordinator,
                request,
                EnrollmentResponseStatus::Active,
                "device-1",
                base(),
                base(),
            );
            response.token_id = "wrong-token".into();
            response.sign(&coordinator).unwrap();
            Ok(response)
        });
        let token = test_token(
            &fixture.coordinator,
            "30000000000000000000000000000009",
            TokenKind::SingleDevice,
            Some("device-1"),
            1,
            9,
        );
        fixture.write_token(&token);
        let mut worker = fixture.worker();
        assert_eq!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Failed
        );
        assert_eq!(fixture.status().state, "failed:enrollment.request_mismatch");
        assert!(!fixture.pending_path.exists());
        assert_eq!(
            fixture
                .identity_store
                .load()
                .unwrap()
                .enrollment
                .nodes
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn display_code_generation_is_rate_limited_between_flows() {
        let fixture = Fixture::new(|request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            Ok(response_for(
                &coordinator,
                request,
                EnrollmentResponseStatus::Active,
                request
                    .token
                    .host_binding
                    .as_deref()
                    .unwrap_or(request.hostname.as_str()),
                base(),
                base(),
            ))
        });
        let first = test_token(
            &fixture.coordinator,
            "4000000000000000000000000000000a",
            TokenKind::SingleDevice,
            Some("device-a"),
            1,
            10,
        );
        fixture.write_token(&first);
        let mut worker = fixture.worker();
        assert_eq!(
            worker.run_once(base()).await.unwrap(),
            EnrollmentStep::Active
        );
        let second = test_token(
            &fixture.coordinator,
            "5000000000000000000000000000000b",
            TokenKind::SingleDevice,
            Some("device-b"),
            1,
            11,
        );
        fixture.replace_token(&second);
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(2))
                .await
                .unwrap(),
            EnrollmentStep::Retry { delay_secs: 8 }
        );
        assert_eq!(fixture.requests().len(), 1);
        assert_eq!(
            worker
                .run_once(base() + chrono::Duration::seconds(10))
                .await
                .unwrap(),
            EnrollmentStep::Active
        );
        assert_eq!(
            fixture.requests().last().unwrap().token.token_id,
            second.token_id
        );
    }

    #[tokio::test]
    async fn worker_run_stops_on_daemon_shutdown() {
        let fixture = Fixture::new(|request| {
            let coordinator = NodeKeypair::from_secret_bytes([211; 32]);
            Ok(response_for(
                &coordinator,
                request,
                EnrollmentResponseStatus::Pending,
                &format!("node-{}", &request.node_id.to_hex()[..12]),
                nod_domain::time::now(),
                nod_domain::time::now(),
            ))
        });
        let now = nod_domain::time::now();
        let mut token = test_token(
            &fixture.coordinator,
            "20000000000000000000000000000008",
            TokenKind::Batch,
            None,
            2,
            8,
        );
        token.issued_at = now - chrono::Duration::seconds(60);
        token.expires_at = now + chrono::Duration::seconds(3_600);
        token.nonce = Nonce::from_bytes([8; 32]);
        token.sign(&fixture.coordinator).unwrap();
        fixture.write_token(&token);
        let worker = fixture.worker();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown_rx));
        tokio::time::sleep(Duration::from_millis(150)).await;
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), join)
            .await
            .expect("worker stops promptly")
            .unwrap();
    }
}
