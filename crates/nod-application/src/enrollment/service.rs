//! Coordinator enrollment service (ADR-092).
//!
//! Owns the coordinator signing key, configuration, registry store, in-memory
//! rate/nonce guards, metrics, audit and optional event sink. All state
//! mutations run through the store transaction port; transitions drive signed
//! audit entries and secret-free events.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use nod_domain::actor::Actor;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::enrollment::{
    DeviceStateFilter, EnrollmentDeviceSummary, EnrollmentError, EnrollmentMetrics,
    EnrollmentRegistryDocument, EnrollmentRequestV1, EnrollmentResponseV1,
    EnrollmentRuntimeMetrics, EnrollmentTokenSummary, EnrollmentTokenV1, TokenKind,
    TokenStatusFilter, Transition, CLOCK_SKEW_SECS, ENROLLMENT_RESPONSE_WINDOW_SECS,
    ENROLLMENT_TOKEN_SCHEMA_VERSION, MAX_TOKEN_LIFETIME_SECS, MIN_TOKEN_LIFETIME_SECS,
    NONCE_GUARD_MAX_ENTRIES, RATE_WINDOW_MAX_ENTRIES,
};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::node_config::CoordinatorEnrollmentConfig;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::enrollment::{
    EnrollmentGatePort, EnrollmentProtocolError, EnrollmentProtocolHandlerPort,
    EnrollmentRegistryStorePort, GateState,
};
use nod_domain::ports::events::EventSink;
use nod_domain::time::{now, Timestamp};
use nod_domain::trust::Principal;

/// Default token lifetime offered by `enrollment_token_issue` (24 hours).
pub const DEFAULT_TOKEN_TTL_SECS: u64 = 86_400;
/// Default per-node-id rate window (60 seconds).
const RATE_WINDOW_SECS: i64 = 60;

/// Audit actor/principal context for operator-driven transitions.
#[derive(Debug, Clone)]
pub struct EnrollmentOperator {
    /// Authenticated local actor.
    pub actor: Actor,
    /// Full principal (platform/peer), when present.
    pub principal: Option<Principal>,
    /// Catalog capability id for the operation, when applicable.
    pub capability: Option<String>,
    /// Consumed approval id, when supplied.
    pub approval_id: Option<String>,
}

impl EnrollmentOperator {
    /// Builds an operator context from an actor.
    pub fn actor(actor: Actor) -> Self {
        Self {
            actor,
            principal: None,
            capability: None,
            approval_id: None,
        }
    }
}

/// Parameters for `enrollment_token_issue`.
#[derive(Debug, Clone)]
pub struct TokenIssueParams {
    /// Token kind.
    pub kind: TokenKind,
    /// Optional host binding (single-device only).
    pub host_binding: Option<String>,
    /// Optional old active device (re-enrollment token).
    pub replaces_node_id: Option<NodeId>,
    /// Explicit max uses (required for batch; fixed to 1 for single-device).
    pub max_uses: Option<u32>,
    /// Lifetime in seconds (default 86400; 300..=2592000).
    pub ttl_secs: Option<u64>,
    /// Issuing operator principal display id.
    pub issued_by: String,
}

/// Issued credential and metadata returned once to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedEnrollmentToken {
    /// Complete signed token document (credential).
    pub token: EnrollmentTokenV1,
    /// Secret-free metadata summary.
    pub summary: EnrollmentTokenSummary,
}

/// Coordinated status view for `enrollment_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentStatusView {
    /// Whether coordinator enrollment is enabled (always true for a live
    /// service; disabled coordinators fail `enrollment.disabled`).
    pub enabled: bool,
    /// Coordinator node id.
    pub coordinator_node_id: NodeId,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Device/token counts (gauges derived on read).
    pub counts: EnrollmentCountsView,
    /// Configured limits.
    pub limits: EnrollmentLimitsView,
    /// Enrollment metrics.
    pub metrics: EnrollmentMetrics,
}

/// Read-only counts/gauges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentCountsView {
    /// Pending devices.
    pub devices_pending: u64,
    /// Active devices.
    pub devices_active: u64,
    /// Rejected devices.
    pub devices_rejected: u64,
    /// Expired devices.
    pub devices_expired: u64,
    /// Revoked devices.
    pub devices_revoked: u64,
    /// Active tokens at read time.
    pub tokens_active: u64,
    /// Revoked tokens.
    pub tokens_revoked: u64,
    /// Expired tokens.
    pub tokens_expired: u64,
    /// Retained token records.
    pub tokens_total: u64,
}

/// Configured coordinator enrollment limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentLimitsView {
    /// Pending device retention in seconds.
    pub pending_ttl_secs: u64,
    /// Maximum pending devices.
    pub max_pending_devices: u32,
    /// Maximum retained token records.
    pub max_tokens: u32,
    /// Per-node-id requests per minute.
    pub rate_limit_per_minute: u32,
}

#[derive(Debug, Default)]
struct RateWindows {
    windows: BTreeMap<NodeId, VecDeque<Timestamp>>,
}

impl RateWindows {
    fn prune(&mut self, now: Timestamp) {
        let cutoff = now - chrono::Duration::seconds(RATE_WINDOW_SECS);
        let mut empty = Vec::new();
        for (node_id, window) in self.windows.iter_mut() {
            while window.front().is_some_and(|at| *at <= cutoff) {
                window.pop_front();
            }
            if window.is_empty() {
                empty.push(*node_id);
            }
        }
        for node_id in empty {
            self.windows.remove(&node_id);
        }
    }

    fn check_and_record(&mut self, node_id: NodeId, now: Timestamp, limit: u32) -> Result<(), u64> {
        self.prune(now);
        if self.windows.len() >= RATE_WINDOW_MAX_ENTRIES && !self.windows.contains_key(&node_id) {
            // Bound table size by evicting the node with the oldest request.
            if let Some((oldest_id, _)) = self
                .windows
                .iter()
                .min_by_key(|(_, window)| window.front().copied())
            {
                let oldest_id = *oldest_id;
                self.windows.remove(&oldest_id);
            }
        }
        let window = self.windows.entry(node_id).or_default();
        if window.len() >= limit as usize {
            let oldest = window.front().copied().unwrap_or(now);
            let elapsed = (now - oldest).num_seconds().max(0);
            let retry_after = (RATE_WINDOW_SECS - elapsed).clamp(1, RATE_WINDOW_SECS) as u64;
            return Err(retry_after);
        }
        window.push_back(now);
        Ok(())
    }
}

#[derive(Debug, Default)]
struct NonceGuard {
    entries: BTreeMap<(NodeId, Nonce), Timestamp>,
}

impl NonceGuard {
    fn check(
        &mut self,
        node_id: NodeId,
        nonce: &Nonce,
        now: Timestamp,
    ) -> Result<(), EnrollmentError> {
        self.entries.retain(|_, expires_at| *expires_at > now);
        if self.entries.contains_key(&(node_id, *nonce)) {
            return Err(EnrollmentError::NonceReplay);
        }
        if self.entries.len() >= NONCE_GUARD_MAX_ENTRIES {
            return Err(EnrollmentError::RateLimited);
        }
        Ok(())
    }

    fn record(&mut self, node_id: NodeId, nonce: Nonce, expires_at: Timestamp) {
        if self.entries.len() >= NONCE_GUARD_MAX_ENTRIES {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, expiry)| **expiry)
                .map(|(key, _)| *key)
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert((node_id, nonce), expires_at);
    }
}

type Capture<T> = Arc<Mutex<Option<(Result<T, EnrollmentError>, Vec<Transition>)>>>;

/// Shared mutable coordinate-enrollment service (cheaply cloneable).
#[derive(Clone)]
pub struct EnrollmentService {
    inner: Arc<Inner>,
}

struct Inner {
    keypair: Arc<NodeKeypair>,
    config: CoordinatorEnrollmentConfig,
    tenant: String,
    trust_domain: String,
    store: Arc<dyn EnrollmentRegistryStorePort>,
    audit: Option<Arc<dyn AuditStorePort>>,
    events: Option<Arc<dyn EventSink>>,
    runtime_metrics: Arc<Mutex<EnrollmentRuntimeMetrics>>,
    rate: Arc<Mutex<RateWindows>>,
    nonces: Arc<Mutex<NonceGuard>>,
    request_gate: tokio::sync::Mutex<()>,
    random: Box<dyn Fn(usize) -> Vec<u8> + Send + Sync>,
}

impl std::fmt::Debug for EnrollmentService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrollmentService")
            .field("coordinator_node_id", &self.inner.keypair.node_id())
            .field("tenant", &self.inner.tenant)
            .field("trust_domain", &self.inner.trust_domain)
            .finish_non_exhaustive()
    }
}

fn default_random_bytes(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        out.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    out.truncate(len);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn store_error_to_enrollment(error: NodError) -> EnrollmentError {
    match error {
        NodError::Enrollment(error) => error,
        _ => EnrollmentError::Storage,
    }
}

impl EnrollmentService {
    /// Builds the service; validates coordinator enrollment limits and
    /// bindings.
    pub fn new(
        keypair: Arc<NodeKeypair>,
        config: CoordinatorEnrollmentConfig,
        tenant: impl Into<String>,
        trust_domain: impl Into<String>,
        store: Arc<dyn EnrollmentRegistryStorePort>,
        audit: Option<Arc<dyn AuditStorePort>>,
        events: Option<Arc<dyn EventSink>>,
    ) -> Result<Self, NodError> {
        let tenant = tenant.into();
        let trust_domain = trust_domain.into();
        if tenant.trim().is_empty() || trust_domain.trim().is_empty() {
            return Err(NodError::config(
                "coordinator enrollment requires non-empty trust.tenant and trust.trust_domain",
            ));
        }
        config.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                keypair,
                config,
                tenant,
                trust_domain,
                store,
                audit,
                events,
                runtime_metrics: Arc::new(Mutex::new(EnrollmentRuntimeMetrics::default())),
                rate: Arc::new(Mutex::new(RateWindows::default())),
                nonces: Arc::new(Mutex::new(NonceGuard::default())),
                request_gate: tokio::sync::Mutex::new(()),
                random: Box::new(default_random_bytes),
            }),
        })
    }

    /// Shares a daemon runtime metrics handle.
    pub fn with_runtime_metrics(mut self, handle: Arc<Mutex<EnrollmentRuntimeMetrics>>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.runtime_metrics = handle;
        }
        self
    }

    /// Replaces the randomness source (tests).
    pub fn with_random_source(
        mut self,
        random: impl Fn(usize) -> Vec<u8> + Send + Sync + 'static,
    ) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.random = Box::new(random);
        }
        self
    }

    /// Shared runtime metrics handle.
    pub fn runtime_metrics_handle(&self) -> Arc<Mutex<EnrollmentRuntimeMetrics>> {
        self.inner.runtime_metrics.clone()
    }

    /// Coordinator node id.
    pub fn coordinator_node_id(&self) -> NodeId {
        self.inner.keypair.node_id()
    }

    /// Coordinator configuration.
    pub fn config(&self) -> &CoordinatorEnrollmentConfig {
        &self.inner.config
    }

    /// Tenant binding.
    pub fn tenant(&self) -> &str {
        &self.inner.tenant
    }

    /// Trust-domain binding.
    pub fn trust_domain(&self) -> &str {
        &self.inner.trust_domain
    }

    fn random_bytes(&self, len: usize) -> Vec<u8> {
        (self.inner.random)(len)
    }

    fn bump_metric(&self, update: impl FnOnce(&mut EnrollmentRuntimeMetrics)) {
        let mut metrics = self
            .inner
            .runtime_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut metrics);
    }

    async fn load_view(
        &self,
        now: Timestamp,
    ) -> Result<EnrollmentRegistryDocument, EnrollmentError> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut document = service
                .inner
                .store
                .load()
                .map_err(store_error_to_enrollment)?;
            let _ = document.cleanup(now);
            Ok(document)
        })
        .await
        .map_err(|_| EnrollmentError::Storage)?
    }

    async fn record_transitions(
        &self,
        transitions: &[Transition],
        operator: Option<&EnrollmentOperator>,
    ) {
        if transitions.is_empty() {
            return;
        }
        for transition in transitions {
            if let Some(sink) = &self.inner.events {
                sink.emit(event_for_transition(transition));
            }
            if let Some(audit) = &self.inner.audit {
                let entry = audit_entry_for_transition(
                    transition,
                    operator,
                    &self.inner.keypair.node_id(),
                    &self.inner.tenant,
                );
                if let Err(error) = audit.record(entry).await {
                    tracing::warn!(%error, "failed to record enrollment audit entry");
                }
            }
        }
    }

    /// Issues a signed token after durable registry commit.
    pub async fn issue_token(
        &self,
        params: TokenIssueParams,
        operator: &EnrollmentOperator,
        now: Timestamp,
    ) -> Result<IssuedEnrollmentToken, EnrollmentError> {
        let ttl_secs = params.ttl_secs.unwrap_or(DEFAULT_TOKEN_TTL_SECS);
        if !(MIN_TOKEN_LIFETIME_SECS..=MAX_TOKEN_LIFETIME_SECS).contains(&ttl_secs) {
            return Err(EnrollmentError::InvalidRequest);
        }
        if let Some(host) = &params.host_binding {
            let trimmed = host.trim();
            if trimmed.is_empty() || host.len() > 255 || host.chars().any(char::is_control) {
                return Err(EnrollmentError::InvalidRequest);
            }
        }
        let max_uses = match params.kind {
            TokenKind::SingleDevice => {
                if params.max_uses.is_some_and(|value| value != 1) {
                    return Err(EnrollmentError::InvalidRequest);
                }
                if params.replaces_node_id.is_some() && params.host_binding.is_none() {
                    return Err(EnrollmentError::InvalidRequest);
                }
                1
            }
            TokenKind::Batch => {
                if params.host_binding.is_some() || params.replaces_node_id.is_some() {
                    return Err(EnrollmentError::InvalidRequest);
                }
                let uses = params.max_uses.ok_or(EnrollmentError::InvalidRequest)?;
                if !(1..=1000).contains(&uses) {
                    return Err(EnrollmentError::InvalidRequest);
                }
                uses
            }
        };
        let token_id = hex_encode(&self.random_bytes(16));
        let nonce_bytes: [u8; 32] = self
            .random_bytes(32)
            .try_into()
            .map_err(|_| EnrollmentError::Storage)?;
        let issued_at = now;
        let expires_secs = i64::try_from(ttl_secs).map_err(|_| EnrollmentError::InvalidRequest)?;
        let expires_at = issued_at + chrono::Duration::seconds(expires_secs);
        let mut token = EnrollmentTokenV1 {
            schema_version: ENROLLMENT_TOKEN_SCHEMA_VERSION,
            token_id: token_id.clone(),
            kind: params.kind,
            tenant: self.inner.tenant.clone(),
            trust_domain: self.inner.trust_domain.clone(),
            coordinator_node_id: self.inner.keypair.node_id(),
            issued_by: params.issued_by.clone(),
            issued_at,
            expires_at,
            max_uses,
            host_binding: params.host_binding.clone(),
            replaces_node_id: params.replaces_node_id,
            nonce: Nonce::from_bytes(nonce_bytes),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        token.sign(&self.inner.keypair)?;

        let service = self.clone();
        let token_for_tx = token.clone();
        let params_for_tx = params.clone();
        let (result, transitions) = tokio::task::spawn_blocking(move || {
            let capture: Capture<EnrollmentTokenSummary> = Arc::new(Mutex::new(None));
            let capture_clone = capture.clone();
            let transact_result = service.inner.store.transact(&mut |doc| {
                let mut transitions = doc.cleanup(now);
                let outcome = (|| -> Result<EnrollmentTokenSummary, EnrollmentError> {
                    if let Some(old_node_id) = params_for_tx.replaces_node_id {
                        let host_binding = params_for_tx
                            .host_binding
                            .as_deref()
                            .ok_or(EnrollmentError::InvalidRequest)?;
                        let old = doc
                            .devices
                            .get(&old_node_id)
                            .ok_or(EnrollmentError::ReEnrollmentTarget)?;
                        if old.state != nod_domain::enrollment::EnrollmentDeviceState::Active
                            || old.tenant != doc.tenant
                            || old.trust_domain != doc.trust_domain
                            || doc.hostnames.get(&old.hostname) != Some(&old_node_id)
                        {
                            return Err(EnrollmentError::ReEnrollmentTarget);
                        }
                        if old.hostname != host_binding {
                            return Err(EnrollmentError::ReEnrollmentMismatch);
                        }
                    }
                    let (issued, issue_transitions) =
                        doc.issue(&token_for_tx, now, service.inner.config.max_tokens);
                    transitions.extend(issue_transitions);
                    let record = issued?;
                    Ok(EnrollmentTokenSummary {
                        token_id: record.token_id.clone(),
                        kind: record.kind,
                        issued_by: record.issued_by.clone(),
                        issued_at: record.issued_at,
                        expires_at: record.expires_at,
                        max_uses: record.max_uses,
                        used: record.uses.len() as u32,
                        host_binding: record.host_binding.clone(),
                        replaces_node_id: record.replaces_node_id,
                        status: record.status(now),
                        revoked_at: record.revoked_at,
                        revoked_by: record.revoked_by.clone(),
                        revoke_reason: record.revoke_reason.clone(),
                    })
                })();
                *capture_clone
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some((outcome, transitions));
                Ok(())
            });
            match transact_result {
                Ok(()) => {
                    let taken = capture
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .unwrap_or((Err(EnrollmentError::Storage), Vec::new()));
                    (taken.0, taken.1)
                }
                Err(error) => (Err(store_error_to_enrollment(error)), Vec::new()),
            }
        })
        .await
        .map_err(|_| EnrollmentError::Storage)?;
        if matches!(result, Err(EnrollmentError::Busy)) {
            self.bump_metric(|metrics| {
                metrics.registry_lock_timeouts_total =
                    metrics.registry_lock_timeouts_total.saturating_add(1);
            });
        }
        self.record_transitions(&transitions, Some(operator)).await;
        let summary = result?;
        Ok(IssuedEnrollmentToken { token, summary })
    }

    /// Idempotently revokes a token.
    pub async fn revoke_token(
        &self,
        token_id: &str,
        reason: Option<String>,
        operator: &EnrollmentOperator,
        now: Timestamp,
    ) -> Result<EnrollmentTokenSummary, EnrollmentError> {
        let service = self.clone();
        let token_id = token_id.to_string();
        let revoked_by = operator_principal_id(operator);
        let reason_for_tx = reason.clone();
        let (result, transitions) = tokio::task::spawn_blocking(move || {
            let capture: Capture<EnrollmentTokenSummary> = Arc::new(Mutex::new(None));
            let capture_clone = capture.clone();
            let transact_result = service.inner.store.transact(&mut |doc| {
                let (result, transitions) =
                    doc.revoke(&token_id, &revoked_by, reason_for_tx.clone(), now);
                let mapped = result.map(|record| EnrollmentTokenSummary {
                    token_id: record.token_id.clone(),
                    kind: record.kind,
                    issued_by: record.issued_by.clone(),
                    issued_at: record.issued_at,
                    expires_at: record.expires_at,
                    max_uses: record.max_uses,
                    used: record.uses.len() as u32,
                    host_binding: record.host_binding.clone(),
                    replaces_node_id: record.replaces_node_id,
                    status: record.status(now),
                    revoked_at: record.revoked_at,
                    revoked_by: record.revoked_by.clone(),
                    revoke_reason: record.revoke_reason.clone(),
                });
                *capture_clone
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((mapped, transitions));
                Ok(())
            });
            match transact_result {
                Ok(()) => {
                    let taken = capture
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .unwrap_or((Err(EnrollmentError::Storage), Vec::new()));
                    (taken.0, taken.1)
                }
                Err(error) => (Err(store_error_to_enrollment(error)), Vec::new()),
            }
        })
        .await
        .map_err(|_| EnrollmentError::Storage)?;
        if matches!(result, Err(EnrollmentError::Busy)) {
            self.bump_metric(|metrics| {
                metrics.registry_lock_timeouts_total =
                    metrics.registry_lock_timeouts_total.saturating_add(1);
            });
        }
        self.record_transitions(&transitions, Some(operator)).await;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn mutate_device(
        &self,
        node_id: NodeId,
        hostname: Option<String>,
        profile: Option<String>,
        reason: Option<String>,
        accept: bool,
        operator: &EnrollmentOperator,
        now: Timestamp,
    ) -> Result<EnrollmentDeviceSummary, EnrollmentError> {
        let service = self.clone();
        let accepted_by = operator_principal_id(operator);
        let (result, transitions) = tokio::task::spawn_blocking(move || {
            let capture: Capture<EnrollmentDeviceSummary> = Arc::new(Mutex::new(None));
            let capture_clone = capture.clone();
            let transact_result = service.inner.store.transact(&mut |doc| {
                let (result, transitions) = if accept {
                    doc.accept(
                        node_id,
                        hostname.clone(),
                        profile.clone(),
                        &accepted_by,
                        now,
                    )
                } else {
                    doc.reject(node_id, reason.clone(), &accepted_by, now)
                };
                let mapped = result.and_then(|record| {
                    doc.list_devices(DeviceStateFilter::All)
                        .into_iter()
                        .find(|summary| summary.node_id == record.node_id)
                        .ok_or(EnrollmentError::InvalidState)
                });
                *capture_clone
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((mapped, transitions));
                Ok(())
            });
            match transact_result {
                Ok(()) => {
                    let taken = capture
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .unwrap_or((Err(EnrollmentError::Storage), Vec::new()));
                    (taken.0, taken.1)
                }
                Err(error) => (Err(store_error_to_enrollment(error)), Vec::new()),
            }
        })
        .await
        .map_err(|_| EnrollmentError::Storage)?;
        if matches!(result, Err(EnrollmentError::Busy)) {
            self.bump_metric(|metrics| {
                metrics.registry_lock_timeouts_total =
                    metrics.registry_lock_timeouts_total.saturating_add(1);
            });
        }
        self.record_transitions(&transitions, Some(operator)).await;
        result
    }

    /// Accepts a pending device (idempotent for already active devices).
    pub async fn accept_device(
        &self,
        node_id: NodeId,
        hostname: Option<String>,
        profile: Option<String>,
        operator: &EnrollmentOperator,
        now: Timestamp,
    ) -> Result<EnrollmentDeviceSummary, EnrollmentError> {
        self.mutate_device(node_id, hostname, profile, None, true, operator, now)
            .await
    }

    /// Rejects a pending device (idempotent for already rejected devices).
    pub async fn reject_device(
        &self,
        node_id: NodeId,
        reason: Option<String>,
        operator: &EnrollmentOperator,
        now: Timestamp,
    ) -> Result<EnrollmentDeviceSummary, EnrollmentError> {
        self.mutate_device(node_id, None, None, reason, false, operator, now)
            .await
    }

    /// Lists token metadata (cleanup applied to an in-memory view).
    pub async fn list_tokens(
        &self,
        filter: TokenStatusFilter,
        now: Timestamp,
    ) -> Result<Vec<EnrollmentTokenSummary>, EnrollmentError> {
        let document = self.load_view(now).await?;
        Ok(document.list_tokens(filter, now))
    }

    /// Lists devices (cleanup applied to an in-memory view).
    pub async fn list_devices(
        &self,
        filter: DeviceStateFilter,
        now: Timestamp,
    ) -> Result<Vec<EnrollmentDeviceSummary>, EnrollmentError> {
        let document = self.load_view(now).await?;
        Ok(document.list_devices(filter))
    }

    /// Coordinator enrollment status snapshot (cleanup applied in memory).
    pub async fn status(&self, now: Timestamp) -> Result<EnrollmentStatusView, EnrollmentError> {
        let document = self.load_view(now).await?;
        let mut counts = EnrollmentCountsView::default();
        for device in document.devices.values() {
            match device.state {
                nod_domain::enrollment::EnrollmentDeviceState::Pending => {
                    counts.devices_pending += 1
                }
                nod_domain::enrollment::EnrollmentDeviceState::Active => counts.devices_active += 1,
                nod_domain::enrollment::EnrollmentDeviceState::Rejected => {
                    counts.devices_rejected += 1
                }
                nod_domain::enrollment::EnrollmentDeviceState::Expired => {
                    counts.devices_expired += 1
                }
                nod_domain::enrollment::EnrollmentDeviceState::Revoked => {
                    counts.devices_revoked += 1
                }
            }
        }
        for token in document.tokens.values() {
            match token.status(now) {
                nod_domain::enrollment::TokenStatus::Active => counts.tokens_active += 1,
                nod_domain::enrollment::TokenStatus::Revoked => counts.tokens_revoked += 1,
                nod_domain::enrollment::TokenStatus::Expired => counts.tokens_expired += 1,
            }
        }
        counts.tokens_total = document.tokens.len() as u64;
        let counters = &document.counters;
        let runtime = self
            .inner
            .runtime_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let metrics = EnrollmentMetrics {
            token_issued_total: counters.token_issued,
            token_revoked_total: counters.token_revoked,
            requests_total: runtime.requests_total,
            requests_accepted_total: counters.uses_accepted,
            requests_rejected_total: runtime.requests_rejected_total,
            idempotent_retries_total: runtime.idempotent_retries_total,
            rate_limited_total: runtime.rate_limited_total,
            devices_rejected_total: counters.devices_rejected,
            devices_expired_total: counters.devices_expired,
            devices_replaced_total: counters.devices_replaced,
            registry_lock_timeouts_total: runtime.registry_lock_timeouts_total,
            devices_pending: counts.devices_pending,
            devices_active: counts.devices_active,
            tokens_active: counts.tokens_active,
        };
        Ok(EnrollmentStatusView {
            enabled: true,
            coordinator_node_id: self.inner.keypair.node_id(),
            tenant: self.inner.tenant.clone(),
            trust_domain: self.inner.trust_domain.clone(),
            counts,
            limits: EnrollmentLimitsView {
                pending_ttl_secs: self.inner.config.pending_ttl_secs,
                max_pending_devices: self.inner.config.max_pending_devices,
                max_tokens: self.inner.config.max_tokens,
                rate_limit_per_minute: self.inner.config.rate_limit_per_minute,
            },
            metrics,
        })
    }

    /// Periodic cleanup tick: persists cleanup and emits transitions exactly
    /// once. Returns the number of transitions emitted.
    pub async fn cleanup_tick(&self, now: Timestamp) -> Result<usize, EnrollmentError> {
        let service = self.clone();
        let (result, transitions) = tokio::task::spawn_blocking(move || {
            let capture: Arc<Mutex<Option<Vec<Transition>>>> = Arc::new(Mutex::new(None));
            let capture_clone = capture.clone();
            let transact_result = service.inner.store.transact(&mut |doc| {
                let transitions = doc.cleanup(now);
                *capture_clone
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(transitions);
                Ok(())
            });
            match transact_result {
                Ok(()) => {
                    let transitions = capture
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .unwrap_or_default();
                    (Ok(transitions.len()), transitions)
                }
                Err(error) => (Err(store_error_to_enrollment(error)), Vec::new()),
            }
        })
        .await
        .map_err(|_| EnrollmentError::Storage)?;
        if matches!(result, Err(EnrollmentError::Busy)) {
            self.bump_metric(|metrics| {
                metrics.registry_lock_timeouts_total =
                    metrics.registry_lock_timeouts_total.saturating_add(1);
            });
        }
        self.record_transitions(&transitions, None).await;
        result
    }

    async fn handle_enrollment_inner(
        &self,
        request: EnrollmentRequestV1,
        session_node_id: NodeId,
        now: Timestamp,
        retry_only: bool,
    ) -> Result<EnrollmentResponseV1, EnrollmentProtocolError> {
        let _gate = self.inner.request_gate.lock().await;

        // Step 1: request field bounds; failures do not count as requests.
        if let Err(error) = request.validate_fields() {
            return Err(EnrollmentProtocolError::new(error));
        }

        // Step 2: in-memory per-node-id rate limit; every request passing
        // step 1 is counted.
        self.bump_metric(|metrics| {
            metrics.requests_total = metrics.requests_total.saturating_add(1);
        });
        let rate_result = {
            let mut rate = self
                .inner
                .rate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            rate.check_and_record(
                session_node_id,
                now,
                self.inner.config.rate_limit_per_minute,
            )
        };
        if let Err(retry_after) = rate_result {
            self.bump_metric(|metrics| {
                metrics.rate_limited_total = metrics.rate_limited_total.saturating_add(1);
                metrics.requests_rejected_total = metrics.requests_rejected_total.saturating_add(1);
            });
            return Err(EnrollmentProtocolError::with_retry_after(
                EnrollmentError::RateLimited,
                retry_after,
            ));
        }

        let service = self.clone();
        let request_for_tx = request.clone();
        let (result, transitions, recorded_nonce) = tokio::task::spawn_blocking(move || {
            let capture: Capture<nod_domain::enrollment::registry::RedeemOutcome> =
                Arc::new(Mutex::new(None));
            let capture_clone = capture.clone();
            let nonces = service.inner.nonces.clone();
            let transact_result = service.inner.store.transact(&mut |doc| {
                let (result, transitions) = doc.redeem_with_mode(
                    &request_for_tx,
                    session_node_id,
                    service.inner.config.pending_ttl_secs,
                    service.inner.config.max_pending_devices,
                    now,
                    retry_only,
                    &mut |nonce| {
                        let mut guard = nonces
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.check(session_node_id, nonce, now)
                    },
                );
                *capture_clone
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((result, transitions));
                Ok(())
            });
            match transact_result {
                Ok(()) => {
                    let taken = capture
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .unwrap_or((Err(EnrollmentError::Storage), Vec::new()));
                    let success = taken.0.is_ok();
                    if success {
                        let expiry = request_for_tx.expires_at
                            + chrono::Duration::seconds(CLOCK_SKEW_SECS as i64);
                        let mut guard = nonces
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.record(session_node_id, request_for_tx.nonce, expiry);
                    }
                    (taken.0, taken.1, success)
                }
                Err(error) => (Err(store_error_to_enrollment(error)), Vec::new(), false),
            }
        })
        .await
        .map_err(|_| EnrollmentProtocolError::new(EnrollmentError::Storage))?;

        if let Err(EnrollmentError::Busy) = &result {
            self.bump_metric(|metrics| {
                metrics.registry_lock_timeouts_total =
                    metrics.registry_lock_timeouts_total.saturating_add(1);
            });
        }
        self.record_transitions(&transitions, None).await;

        match result {
            Ok(outcome) => {
                if outcome.idempotent_retry {
                    self.bump_metric(|metrics| {
                        metrics.idempotent_retries_total =
                            metrics.idempotent_retries_total.saturating_add(1);
                    });
                }
                let _ = recorded_nonce;
                let issued_at = now;
                let expires_at =
                    issued_at + chrono::Duration::seconds(ENROLLMENT_RESPONSE_WINDOW_SECS as i64);
                let mut response = EnrollmentResponseV1 {
                    schema_version: ENROLLMENT_TOKEN_SCHEMA_VERSION,
                    token_id: outcome.token_id,
                    node_id: outcome.node_id,
                    coordinator_node_id: outcome.coordinator_node_id,
                    tenant: outcome.tenant,
                    trust_domain: outcome.trust_domain,
                    status: outcome.status,
                    hostname: outcome.hostname,
                    replaces_node_id: outcome.replaces_node_id,
                    first_seen_at: outcome.first_seen_at,
                    enrolled_at: outcome.enrolled_at,
                    pending_expires_at: outcome.pending_expires_at,
                    issued_at,
                    expires_at,
                    nonce: request.nonce,
                    signature: nod_domain::identity::Signature::from_bytes([0; 64]),
                };
                response
                    .sign(&self.inner.keypair)
                    .map_err(EnrollmentProtocolError::new)?;
                Ok(response)
            }
            Err(error) => {
                self.bump_metric(|metrics| {
                    metrics.requests_rejected_total =
                        metrics.requests_rejected_total.saturating_add(1);
                });
                let retry_after = if error == EnrollmentError::RateLimited {
                    Some(RATE_WINDOW_SECS as u64)
                } else {
                    None
                };
                Err(EnrollmentProtocolError {
                    error,
                    retry_after_secs: retry_after,
                })
            }
        }
    }
}

fn operator_principal_id(operator: &EnrollmentOperator) -> String {
    if let Some(principal) = &operator.principal {
        principal.display_id()
    } else if let Some(agent) = &operator.actor.agent {
        format!("agent:{agent}")
    } else {
        format!("user:{}", operator.actor.user)
    }
}

#[async_trait]
impl EnrollmentProtocolHandlerPort for EnrollmentService {
    async fn handle_enrollment(
        &self,
        request: EnrollmentRequestV1,
        session_node_id: NodeId,
        now: Timestamp,
    ) -> Result<EnrollmentResponseV1, EnrollmentProtocolError> {
        self.handle_enrollment_inner(request, session_node_id, now, false)
            .await
    }

    async fn handle_enrollment_retry(
        &self,
        request: EnrollmentRequestV1,
        session_node_id: NodeId,
        now: Timestamp,
    ) -> Result<EnrollmentResponseV1, EnrollmentProtocolError> {
        self.handle_enrollment_inner(request, session_node_id, now, true)
            .await
    }
}

impl EnrollmentGatePort for EnrollmentService {
    fn admission(&self, node_id: &NodeId) -> GateState {
        let Ok(mut document) = self.inner.store.load() else {
            return GateState::Unknown;
        };
        let _ = document.cleanup(now());
        match document.devices.get(node_id) {
            Some(device) => match device.state {
                nod_domain::enrollment::EnrollmentDeviceState::Active => GateState::Active,
                nod_domain::enrollment::EnrollmentDeviceState::Pending => GateState::Pending,
                nod_domain::enrollment::EnrollmentDeviceState::Rejected => GateState::Rejected,
                nod_domain::enrollment::EnrollmentDeviceState::Expired => GateState::Expired,
                nod_domain::enrollment::EnrollmentDeviceState::Revoked => GateState::Revoked,
            },
            None => GateState::Unknown,
        }
    }
}

fn event_for_transition(transition: &Transition) -> Event {
    match transition {
        Transition::TokenIssued {
            token_id,
            kind,
            issued_by,
            expires_at,
            max_uses,
            host_binding,
            replaces_node_id,
        } => Event::EnrollmentTokenIssued {
            token_id: token_id.clone(),
            kind: kind.as_str().to_string(),
            host_binding: host_binding.clone(),
            replaces_node_id: replaces_node_id.map(|node| node.to_hex()),
            max_uses: *max_uses,
            expires_at: *expires_at,
            issued_by: issued_by.clone(),
        },
        Transition::TokenRevoked {
            token_id,
            revoked_by,
            reason,
            revoked_at: _,
            cancelled_nodes: _,
        } => Event::EnrollmentTokenRevoked {
            token_id: token_id.clone(),
            revoked_by: revoked_by.clone(),
            reason: reason.clone(),
        },
        Transition::DevicePending {
            node_id,
            hostname,
            token_id,
            display_code,
            display_label,
            first_seen_at,
            pending_expires_at,
            replaces_node_id: _,
        } => Event::EnrollmentPending {
            node_id: node_id.to_hex(),
            hostname: hostname.clone(),
            token_id: token_id.clone(),
            display_code: display_code.as_str().to_string(),
            display_label: display_label.as_str().to_string(),
            first_seen_at: *first_seen_at,
            pending_expires_at: *pending_expires_at,
        },
        Transition::DeviceActive {
            node_id,
            hostname,
            token_id,
            first_seen_at,
            enrolled_at,
            replaces_node_id,
        } => Event::EnrollmentActive {
            node_id: node_id.to_hex(),
            hostname: hostname.clone(),
            token_id: token_id.clone(),
            first_seen_at: *first_seen_at,
            enrolled_at: *enrolled_at,
            replaces_node_id: replaces_node_id.map(|node| node.to_hex()),
        },
        Transition::DeviceRejected {
            node_id,
            token_id,
            reason,
        } => Event::EnrollmentRejected {
            node_id: node_id.to_hex(),
            token_id: token_id.clone(),
            reason: reason.clone(),
        },
        Transition::DeviceExpired {
            node_id,
            token_id,
            expired_at,
        } => Event::EnrollmentExpired {
            node_id: node_id.to_hex(),
            token_id: token_id.clone(),
            expired_at: *expired_at,
        },
        Transition::DeviceReplaced {
            old_node_id,
            new_node_id,
            hostname,
            token_id,
        } => Event::EnrollmentReplaced {
            old_node_id: old_node_id.to_hex(),
            new_node_id: new_node_id.to_hex(),
            hostname: hostname.clone(),
            token_id: token_id.clone(),
        },
    }
}

fn audit_entry_for_transition(
    transition: &Transition,
    operator: Option<&EnrollmentOperator>,
    coordinator_node_id: &NodeId,
    tenant: &str,
) -> AuditEntry {
    let (transition_name, token_id, node_id, hostname, display_code, display_label, kind, reason) =
        match transition {
            Transition::TokenIssued {
                token_id,
                kind,
                issued_by,
                expires_at: _,
                max_uses: _,
                host_binding: _,
                replaces_node_id: _,
            } => (
                "token_issued",
                Some(token_id.clone()),
                None,
                Some(issued_by.clone()),
                None,
                None,
                Some(kind.as_str().to_string()),
                None,
            ),
            Transition::TokenRevoked {
                token_id,
                revoked_by,
                reason,
                cancelled_nodes,
                revoked_at: _,
            } => {
                let detail_reason = match (reason, cancelled_nodes.is_empty()) {
                    (Some(reason), _) => Some(reason.clone()),
                    (None, true) => None,
                    (None, false) => Some("token_revoked".to_string()),
                };
                (
                    "token_revoked",
                    Some(token_id.clone()),
                    None,
                    Some(revoked_by.clone()),
                    None,
                    None,
                    None,
                    detail_reason,
                )
            }
            Transition::DevicePending {
                node_id,
                hostname,
                token_id,
                display_code,
                display_label,
                ..
            } => (
                "pending",
                Some(token_id.clone()),
                Some(*node_id),
                Some(hostname.clone()),
                Some(display_code.as_str().to_string()),
                Some(display_label.as_str().to_string()),
                None,
                None,
            ),
            Transition::DeviceActive {
                node_id,
                hostname,
                token_id,
                replaces_node_id,
                ..
            } => (
                if replaces_node_id.is_some() {
                    "accepted"
                } else {
                    "active"
                },
                Some(token_id.clone()),
                Some(*node_id),
                Some(hostname.clone()),
                None,
                None,
                None,
                None,
            ),
            Transition::DeviceRejected {
                node_id,
                token_id,
                reason,
            } => (
                "rejected",
                Some(token_id.clone()),
                Some(*node_id),
                None,
                None,
                None,
                None,
                reason.clone(),
            ),
            Transition::DeviceExpired {
                node_id, token_id, ..
            } => (
                "expired",
                Some(token_id.clone()),
                Some(*node_id),
                None,
                None,
                None,
                None,
                None,
            ),
            Transition::DeviceReplaced {
                old_node_id,
                new_node_id,
                hostname,
                token_id,
            } => (
                "replaced",
                Some(token_id.clone()),
                Some(*new_node_id),
                Some(hostname.clone()),
                None,
                None,
                None,
                Some(format!("old_node_id={}", old_node_id.to_hex())),
            ),
        };
    let correlation_id = match (&token_id, node_id) {
        (Some(token_id), Some(node_id)) => format!("enrollment:{token_id}:{}", node_id.to_hex()),
        (Some(token_id), None) => format!("enrollment:{token_id}"),
        _ => "enrollment".to_string(),
    };
    let mut details = serde_json::Map::new();
    details.insert(
        "transition".into(),
        serde_json::Value::String(transition_name.to_string()),
    );
    details.insert(
        "correlation_id".into(),
        serde_json::Value::String(correlation_id.clone()),
    );
    if let Some(token_id) = token_id {
        details.insert("token_id".into(), serde_json::Value::String(token_id));
    }
    if let Some(kind) = kind {
        details.insert("kind".into(), serde_json::Value::String(kind));
    }
    if let Some(node_id) = node_id {
        details.insert(
            "node_id".into(),
            serde_json::Value::String(node_id.to_hex()),
        );
    }
    if let Some(hostname) = hostname {
        details.insert("hostname".into(), serde_json::Value::String(hostname));
    }
    if let Some(display_code) = display_code {
        details.insert(
            "display_code".into(),
            serde_json::Value::String(display_code),
        );
    }
    if let Some(display_label) = display_label {
        details.insert(
            "display_label".into(),
            serde_json::Value::String(display_label),
        );
    }
    if let Some(reason) = reason {
        details.insert("reason".into(), serde_json::Value::String(reason));
    }
    let detail = serde_json::Value::Object(details).to_string();
    let mut entry = AuditEntry::new(
        coordinator_node_id.to_hex(),
        AuditOperation::identity(),
        "completed",
    )
    .with_detail(detail)
    .with_correlation_id(correlation_id);
    if let Some(operator) = operator {
        entry.actor = Some(operator.actor.clone());
        if let Some(principal) = &operator.principal {
            entry.actor_chain = vec![principal.clone()];
        }
        if let Some(capability) = &operator.capability {
            entry.capability = Some(capability.clone());
        }
        if let Some(approval_id) = &operator.approval_id {
            entry.approval_id = Some(approval_id.clone());
        }
    } else {
        entry.actor = Some(Actor::default());
        if let Some(node_id) = node_id {
            entry.actor_chain = vec![Principal::node(node_id, Some(tenant.to_string()))];
        }
        entry.capability = Some("enrollment".to_string());
    }
    entry
}
