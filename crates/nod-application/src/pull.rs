//! Target-side signed pull-permit runtime and worker.
//!
//! The runtime owns the serialized private permit queue. The worker executes
//! accepted permits in sequence through the local capability handler so
//! policy, approvals, artifact trust verification, activation lock and health
//! verification use the same paths as pushed operations.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tokio::sync::{Mutex, MutexGuard, Notify};

use crate::concurrency::elapsed_ms;
use crate::context::AppContext;
use crate::execution::verify_pulled_closure;
use crate::release_authorization::ReleaseAuthorizationService;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::boot_assessment::PULL_LAYOUT_INCOMPATIBLE_CODE;
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::health::{HealthFinding, HealthVerdict};
use nod_domain::local_rollback::{
    LocalRollbackInFlight, LocalRollbackOutcome, LocalRollbackStage, LocalRollbackState,
    LocalRollbackStatus, PULL_CLOSURE_QUARANTINED_CODE, REASON_NO_PREVIOUS_CLOSURE,
    REASON_ROLLBACK_UNHEALTHY,
};
use nod_domain::node_config::GitOpsPullAction;
use nod_domain::permit::{
    GitOpsPermit, PullPermitExecutionRecord, PullPermitExecutionStatus, PullPermitState,
    PullPermitStatus,
};
use nod_domain::ports::capability_executor::{CapabilityExecutorPort, CapabilityRequest};
use nod_domain::ports::pull_permit::PullPermitStatePort;
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_domain::release_authorization::{check_permit, AuthorizationError};
use nod_domain::time::now;
use nod_domain::trust::Principal;

/// Shared target permit runtime: private state store, queue lock and wakeup.
pub struct PullPermitRuntime {
    store: Arc<dyn PullPermitStatePort>,
    lock: Mutex<()>,
    target_host: String,
    allowed_actions: Vec<GitOpsPullAction>,
    release_authorization: std::sync::RwLock<Option<Arc<ReleaseAuthorizationService>>>,
    wake: Notify,
}

impl std::fmt::Debug for PullPermitRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullPermitRuntime")
            .field("target_host", &self.target_host)
            .field("allowed_actions", &self.allowed_actions)
            .finish_non_exhaustive()
    }
}

impl PullPermitRuntime {
    /// Builds a runtime for one target host and allowed action subset.
    pub fn new(
        store: Arc<dyn PullPermitStatePort>,
        target_host: impl Into<String>,
        allowed_actions: Vec<GitOpsPullAction>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            lock: Mutex::new(()),
            target_host: target_host.into(),
            allowed_actions,
            release_authorization: std::sync::RwLock::new(None),
            wake: Notify::new(),
        })
    }

    /// Binds the customer-held release authorization service to this runtime.
    pub fn bind_release_authorization(&self, service: Arc<ReleaseAuthorizationService>) {
        if let Ok(mut slot) = self.release_authorization.write() {
            *slot = Some(service);
        }
    }

    /// The bound customer-held release authorization service, if any.
    pub fn release_authorization(&self) -> Option<Arc<ReleaseAuthorizationService>> {
        self.release_authorization
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// Target hostname permits are bound to.
    pub fn target_host(&self) -> &str {
        &self.target_host
    }

    /// Whether local pull config permits `action`.
    pub fn action_allowed(&self, action: GitOpsPullAction) -> bool {
        self.allowed_actions.contains(&action)
    }

    pub(crate) fn store(&self) -> Arc<dyn PullPermitStatePort> {
        self.store.clone()
    }

    pub(crate) async fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    /// Notifies the worker that a permit was queued.
    pub fn notify(&self) {
        self.wake.notify_one();
    }

    /// Waits until a permit is queued.
    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    /// Loads the state under the runtime lock, creating an empty state when absent.
    pub(crate) async fn load_for_target(&self) -> Result<PullPermitState, NodError> {
        let Some(state) = self.store.load().await? else {
            if let Some(service) = self.release_authorization() {
                service.prune_queued(&BTreeSet::new()).await?;
            }
            return Ok(PullPermitState::new(self.target_host.clone()));
        };
        self.validate_target_binding(&state)?;
        if let Some(service) = self.release_authorization() {
            let pending: BTreeSet<String> = state
                .pending
                .iter()
                .map(|permit| permit.permit_id.clone())
                .collect();
            service.prune_queued(&pending).await?;
        }
        Ok(state)
    }

    pub(crate) fn validate_target_binding(&self, state: &PullPermitState) -> Result<(), NodError> {
        state.validate()?;
        if let Some(target_host) = &state.target_host {
            if target_host != &self.target_host {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    format!(
                        "pull permit state is bound to target host `{target_host}`, not `{}`",
                        self.target_host
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Returns the operator-facing status of the private permit state.
    pub async fn status(&self) -> Result<PullPermitStatus, NodError> {
        let _guard = self.lock().await;
        let state = self.load_for_target().await?;
        Ok(state.status(true))
    }
}

/// Local pull worker that executes accepted permits in sequence.
pub struct PullPermitWorker {
    ctx: Arc<AppContext>,
    runtime: Arc<PullPermitRuntime>,
    executor: Arc<dyn CapabilityExecutorPort>,
    process_lock: Mutex<()>,
    fallback_local_state: std::sync::Mutex<LocalRollbackState>,
}

struct PullFailure {
    stage: &'static str,
    code: String,
    detail: String,
}

impl PullFailure {
    fn from_error(stage: &'static str, error: NodError) -> Self {
        let code = match &error {
            NodError::Policy { code, .. }
            | NodError::Capability { code, .. }
            | NodError::Transport { code, .. }
            | NodError::Artifact { code, .. }
            | NodError::StorePath { code, .. }
            | NodError::GitOps { code, .. } => code.clone(),
            NodError::Authorization { code, .. } => code.clone(),
            NodError::Unauthorized { .. } => "auth.unauthorized".into(),
            NodError::Auth { .. } => "auth".into(),
            NodError::Timeout { .. } => "timeout".into(),
            NodError::Config { .. } => "config".into(),
            _ => "internal".into(),
        };
        let detail = format!("{code}: {error}");
        Self {
            stage,
            code,
            detail,
        }
    }
}

impl PullPermitWorker {
    /// Builds a worker over the application context and local capability handler.
    pub fn new(
        ctx: Arc<AppContext>,
        runtime: Arc<PullPermitRuntime>,
        executor: Arc<dyn CapabilityExecutorPort>,
    ) -> Self {
        Self {
            ctx,
            runtime,
            executor,
            process_lock: Mutex::new(()),
            fallback_local_state: std::sync::Mutex::new(LocalRollbackState::new()),
        }
    }

    fn local_rollback_enabled(&self) -> bool {
        self.ctx
            .node_config()
            .is_some_and(|config| config.local_rollback_effective())
    }

    async fn load_local_rollback_state(&self) -> Result<LocalRollbackState, NodError> {
        match self.ctx.local_rollback_state() {
            Some(store) => Ok(store.load().await?.unwrap_or_default()),
            None => Ok(self
                .fallback_local_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()),
        }
    }

    async fn save_local_rollback_state(&self, state: &LocalRollbackState) -> Result<(), NodError> {
        match self.ctx.local_rollback_state() {
            Some(store) => store.save(state).await,
            None => {
                *self
                    .fallback_local_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = state.clone();
                Ok(())
            }
        }
    }

    async fn customer_held_authorization_check(
        &self,
        permit: &GitOpsPermit,
        now_ts: nod_domain::time::Timestamp,
    ) -> Result<(), PullFailure> {
        let config = self.ctx.node_config().ok_or_else(|| PullFailure {
            stage: "authorization",
            code: AuthorizationError::StateInvalid("node configuration is unavailable".into())
                .code()
                .into(),
            detail: "customer-held worker requires node configuration".into(),
        })?;
        let service = self
            .runtime
            .release_authorization()
            .ok_or_else(|| PullFailure {
                stage: "authorization",
                code: AuthorizationError::StateInvalid(
                    "release authorization service is not bound".into(),
                )
                .code()
                .into(),
                detail: "customer-held worker requires the authorization service".into(),
            })?;
        let authorization = permit
            .release_authorization
            .as_ref()
            .ok_or_else(|| PullFailure {
                stage: "authorization",
                code: AuthorizationError::Missing.code().into(),
                detail: AuthorizationError::Missing.to_string(),
            })?;
        let policy = ReleaseAuthorizationService::policy_for_config(
            config,
            config.trust.tenant.clone(),
            config.trust.trust_domain.clone(),
        )
        .map_err(|error| PullFailure::from_error("authorization", error))?;
        let verified = check_permit(
            permit,
            self.runtime.target_host(),
            authorization,
            &policy,
            now_ts,
        )
        .map_err(|error| {
            PullFailure::from_error("authorization", NodError::authorization(error))
        })?;
        let binding = authorization
            .binding_for(self.runtime.target_host())
            .map_err(|error| {
                PullFailure::from_error("authorization", NodError::authorization(error))
            })?;
        let state = service
            .load_state()
            .await
            .map_err(|error| PullFailure::from_error("authorization", error))?;
        state
            .check_order(verified.release, &binding)
            .map_err(|error| {
                PullFailure::from_error("authorization", NodError::authorization(error))
            })?;
        Ok(())
    }

    /// Current target pull status.
    pub async fn status(&self) -> PullPermitStatus {
        let mut status = match self.runtime.status().await {
            Ok(status) => status,
            Err(_) => PullPermitStatus {
                enabled: true,
                target_host: Some(self.runtime.target_host().to_string()),
                ..Default::default()
            },
        };
        let enabled = self.local_rollback_enabled();
        let state = self.load_local_rollback_state().await.unwrap_or_default();
        status.local_rollback = state.status(enabled);
        status.boot_assessment =
            crate::use_cases::boot_assessment::current_boot_assessment_status(&self.ctx)
                .await
                .unwrap_or_default();
        status
    }

    /// Executes all currently queued permits in sequence and returns the count.
    pub async fn process_pending(&self) -> Result<usize, NodError> {
        let _guard = self.process_lock.lock().await;
        let mut processed = 0usize;
        loop {
            let permit = {
                let _state_guard = self.runtime.lock().await;
                let state = self.runtime.load_for_target().await?;
                let Some(mut permit) = state.next_pending() else {
                    break;
                };
                if let Some(service) = self.runtime.release_authorization() {
                    permit = service.attach_authorization(&permit).await?;
                }
                permit
            };
            let record = self.execute_permit(&permit).await;
            let finished_at = now();
            {
                let _state_guard = self.runtime.lock().await;
                let mut state = self.runtime.load_for_target().await?;
                state.complete(&permit, record.clone(), finished_at);
                self.runtime.store().save(&state).await?;
                if let Some(service) = self.runtime.release_authorization() {
                    service
                        .remove_queued(&permit.permit_id, finished_at)
                        .await?;
                }
            }
            self.emit_executed(&permit, &record);
            self.record_audit(&permit, &record).await;
            processed = processed.saturating_add(1);
        }
        Ok(processed)
    }

    async fn execute_permit(&self, permit: &GitOpsPermit) -> PullPermitExecutionRecord {
        let started = Instant::now();
        let now_ts = now();
        let mut failure: Option<PullFailure> = None;
        let mut health: Option<HealthVerdict> = None;
        let mut findings: Vec<HealthFinding> = Vec::new();
        let mut local_rollback_outcome: Option<LocalRollbackOutcome> = None;
        let mut activated_previous_closure: Option<String> = None;
        let mut stage = "authorization".to_string();
        let rollback_enabled = self.local_rollback_enabled();
        let mut rollback_state: Option<LocalRollbackState> = None;

        let customer_held = self
            .ctx
            .node_config()
            .is_some_and(|config| config.is_customer_held());
        if customer_held {
            if permit.action == GitOpsPullAction::Rollback {
                failure = Some(PullFailure {
                    stage: "authorization",
                    code: AuthorizationError::RollbackRefused.code().into(),
                    detail: AuthorizationError::RollbackRefused.to_string(),
                });
            } else if permit.release_authorization.is_none() {
                failure = Some(PullFailure {
                    stage: "authorization",
                    code: AuthorizationError::Missing.code().into(),
                    detail: AuthorizationError::Missing.to_string(),
                });
            } else if let Err(error) = permit.verify(now_ts) {
                failure = Some(PullFailure::from_error("authorization", error));
            } else if let Err(fail) = self.customer_held_authorization_check(permit, now_ts).await {
                failure = Some(fail);
            }
        }
        if failure.is_none() && !self.runtime.action_allowed(permit.action) {
            failure = Some(PullFailure {
                stage: "policy",
                code: "gitops.permit_action_not_allowed".into(),
                detail: format!(
                    "action `{}` is not enabled in local gitops.pull.actions",
                    permit.action.as_str()
                ),
            });
        }
        if failure.is_none() {
            if let Err(error) = permit.verify(now_ts) {
                failure = Some(PullFailure::from_error("authorization", error));
            }
        }
        if failure.is_none() && permit.action == GitOpsPullAction::Rollback {
            stage = "pull".into();
            let target_running = !permit.expected_closure.is_empty()
                && self.current_closure(permit).await.as_deref()
                    == Some(permit.expected_closure.as_str());
            if target_running {
                // The coordinator's rollback is already complete locally (for
                // example after a device-local rollback): no-op, no second
                // switch (ADR-098).
                stage = "completed".into();
            } else if let Err(error) = self.preflight_rollback_closure(permit).await {
                failure = Some(error);
            } else {
                stage = "rollback".into();
                match self
                    .execute_handler(
                        builtin::EXEC_ROLLBACK,
                        permit,
                        json!({ "host": permit.target_host }),
                        "rollback",
                    )
                    .await
                {
                    Ok(_) => match self.observe_health(permit).await {
                        Ok((verdict, observed_findings)) => {
                            findings = observed_findings;
                            if verdict.is_failure() {
                                failure = Some(PullFailure {
                                    stage: "health",
                                    code: "gitops.pull_health_failed".into(),
                                    detail: format!("health after rollback: {:?}", verdict),
                                });
                                health = Some(verdict);
                            } else {
                                health = Some(verdict);
                                stage = "completed".into();
                            }
                        }
                        Err(error) => failure = Some(PullFailure::from_error("health", error)),
                    },
                    Err(error) => failure = Some(PullFailure::from_error("rollback", error)),
                }
            }
        } else if failure.is_none() {
            stage = "pull".into();
            match self.load_local_rollback_state().await {
                Ok(state) => rollback_state = Some(state),
                Err(error) => {
                    failure = Some(PullFailure::from_error("activation", error));
                }
            }
            if failure.is_none()
                && rollback_enabled
                && rollback_state
                    .as_ref()
                    .is_some_and(|state| state.is_quarantined(&permit.expected_closure))
            {
                failure = Some(PullFailure {
                    stage: "activation",
                    code: PULL_CLOSURE_QUARANTINED_CODE.into(),
                    detail: format!(
                        "closure {} is quarantined after a failed activation health verdict",
                        permit.expected_closure
                    ),
                });
            }
            let existing_inflight = rollback_state
                .as_ref()
                .and_then(|state| state.in_flight.as_ref())
                .filter(|entry| {
                    entry.permit_id == permit.permit_id
                        && entry.target_closure == permit.expected_closure
                })
                .cloned();
            if let Some(entry) = &existing_inflight {
                activated_previous_closure = entry.previous_closure.clone();
            }
            if failure.is_none() && existing_inflight.is_none() {
                if let Err(error) = self.acquire_closure(permit).await {
                    failure = Some(error);
                }
            }
            if failure.is_none() {
                if let Err(error) = crate::use_cases::boot_assessment::check_layout_compatibility(
                    &self.ctx,
                    &permit.expected_closure,
                )
                .await
                {
                    failure = Some(PullFailure {
                        stage: "activation",
                        code: PULL_LAYOUT_INCOMPATIBLE_CODE.into(),
                        detail: error.to_string(),
                    });
                }
            }
            if failure.is_none() {
                stage = "activation".into();
                let already_active = match permit.action {
                    GitOpsPullAction::Switch | GitOpsPullAction::Boot => self
                        .current_closure(permit)
                        .await
                        .is_some_and(|current| current == permit.expected_closure),
                    _ => false,
                };

                let mut handled = false;
                if let Some(inflight) = existing_inflight.clone() {
                    match inflight.stage {
                        LocalRollbackStage::Done => {
                            handled = true;
                            health = inflight.health.clone();
                            local_rollback_outcome = rollback_state
                                .as_ref()
                                .and_then(|state| state.outcome_for_permit(&permit.permit_id))
                                .cloned();
                            if let Some(verdict) = health.clone().filter(HealthVerdict::is_failure)
                            {
                                failure = Some(PullFailure {
                                    stage: "health",
                                    code: "gitops.pull_health_failed".into(),
                                    detail: format!("health after activation: {:?}", verdict),
                                });
                            } else {
                                stage = "verification".into();
                            }
                        }
                        LocalRollbackStage::Observing => {
                            handled = true;
                            let verdict_result = match inflight.health.clone() {
                                Some(verdict) => Ok((verdict, Vec::new())),
                                None => self.observe_health(permit).await,
                            };
                            match verdict_result {
                                Ok((verdict, observed_findings)) => {
                                    findings = observed_findings;
                                    health = Some(verdict.clone());
                                    let (verdict_failure, outcome) = self
                                        .after_activation_verdict(
                                            permit,
                                            permit.action,
                                            inflight.previous_closure.clone(),
                                            verdict,
                                            rollback_enabled,
                                            &mut rollback_state,
                                        )
                                        .await;
                                    local_rollback_outcome = outcome;
                                    if let Some(fail) = verdict_failure {
                                        failure = Some(fail);
                                    } else {
                                        stage = "verification".into();
                                    }
                                }
                                Err(error) => {
                                    failure = Some(PullFailure::from_error("health", error))
                                }
                            }
                        }
                        LocalRollbackStage::RollingBack => {
                            handled = true;
                            let verdict_result = match inflight.health.clone() {
                                Some(verdict) => Ok((verdict, Vec::new())),
                                None => self.observe_health(permit).await,
                            };
                            match verdict_result {
                                Ok((verdict, observed_findings)) => {
                                    findings = observed_findings;
                                    health = Some(verdict.clone());
                                    let (verdict_failure, outcome) = self
                                        .after_activation_verdict(
                                            permit,
                                            permit.action,
                                            inflight.previous_closure.clone(),
                                            verdict,
                                            rollback_enabled,
                                            &mut rollback_state,
                                        )
                                        .await;
                                    local_rollback_outcome = outcome;
                                    if let Some(fail) = verdict_failure {
                                        failure = Some(fail);
                                    } else {
                                        stage = "verification".into();
                                    }
                                }
                                Err(error) => {
                                    failure = Some(PullFailure::from_error("health", error))
                                }
                            }
                        }
                        LocalRollbackStage::Activating => {
                            if already_active {
                                handled = true;
                                match self.observe_health(permit).await {
                                    Ok((verdict, observed_findings)) => {
                                        findings = observed_findings;
                                        health = Some(verdict.clone());
                                        let (verdict_failure, outcome) = self
                                            .after_activation_verdict(
                                                permit,
                                                permit.action,
                                                inflight.previous_closure.clone(),
                                                verdict,
                                                rollback_enabled,
                                                &mut rollback_state,
                                            )
                                            .await;
                                        local_rollback_outcome = outcome;
                                        if let Some(fail) = verdict_failure {
                                            failure = Some(fail);
                                        } else {
                                            stage = "verification".into();
                                        }
                                    }
                                    Err(error) => {
                                        failure = Some(PullFailure::from_error("health", error))
                                    }
                                }
                            }
                        }
                    }
                }

                if !handled {
                    if already_active {
                        stage = "verification".into();
                        match self.observe_health(permit).await {
                            Ok((verdict, observed_findings)) => {
                                findings = observed_findings;
                                health = Some(verdict.clone());
                                if verdict.is_failure() {
                                    failure = Some(PullFailure {
                                        stage: "health",
                                        code: "gitops.pull_health_failed".into(),
                                        detail: format!("health after activation: {:?}", verdict),
                                    });
                                }
                            }
                            Err(error) => failure = Some(PullFailure::from_error("health", error)),
                        }
                    } else {
                        let previous_closure = if let Some(entry) = &existing_inflight {
                            entry.previous_closure.clone()
                        } else {
                            self.current_closure(permit).await
                        };
                        activated_previous_closure = previous_closure.clone();
                        if let Some(state) = rollback_state.as_mut() {
                            state.in_flight = Some(LocalRollbackInFlight {
                                permit_id: permit.permit_id.clone(),
                                target_host: permit.target_host.clone(),
                                action: permit.action,
                                target_closure: permit.expected_closure.clone(),
                                previous_closure: previous_closure.clone(),
                                stage: LocalRollbackStage::Activating,
                                health: None,
                                started_at: now_ts,
                            });
                            if let Err(error) = self.save_local_rollback_state(state).await {
                                failure = Some(PullFailure::from_error("activation", error));
                            }
                        }
                        if failure.is_none() {
                            match self
                                .execute_handler(
                                    builtin::EXEC_ACTIVATE,
                                    permit,
                                    json!({
                                        "host": permit.target_host,
                                        "closure": permit.expected_closure,
                                        "action": permit.action.as_str(),
                                        "verbose": false,
                                    }),
                                    "activate",
                                )
                                .await
                            {
                                Ok(result) => {
                                    findings = parse_findings(&result);
                                    match parse_health_verdict(&result, "exec.activate") {
                                        Ok(verdict) => {
                                            health = Some(verdict.clone());
                                            if let Some(state) = rollback_state.as_mut() {
                                                if let Some(entry) = state.in_flight.as_mut() {
                                                    if entry.permit_id == permit.permit_id {
                                                        entry.stage = LocalRollbackStage::Observing;
                                                        entry.health = Some(verdict.clone());
                                                    }
                                                }
                                                if let Err(error) =
                                                    self.save_local_rollback_state(state).await
                                                {
                                                    failure = Some(PullFailure::from_error(
                                                        "activation",
                                                        error,
                                                    ));
                                                }
                                            }
                                            if failure.is_none() {
                                                let (verdict_failure, outcome) = self
                                                    .after_activation_verdict(
                                                        permit,
                                                        permit.action,
                                                        previous_closure,
                                                        verdict,
                                                        rollback_enabled,
                                                        &mut rollback_state,
                                                    )
                                                    .await;
                                                local_rollback_outcome = outcome;
                                                if let Some(fail) = verdict_failure {
                                                    failure = Some(fail);
                                                } else {
                                                    stage = "verification".into();
                                                }
                                            }
                                        }
                                        Err(error) => {
                                            failure = Some(PullFailure::from_error("health", error))
                                        }
                                    }
                                }
                                Err(error) => {
                                    if let Some(state) = rollback_state.as_mut() {
                                        if state.in_flight.as_ref().is_some_and(|entry| {
                                            entry.permit_id == permit.permit_id
                                        }) {
                                            state.in_flight = None;
                                            if let Err(save_error) =
                                                self.save_local_rollback_state(state).await
                                            {
                                                tracing::warn!(
                                                    %save_error,
                                                    "failed to save local rollback state"
                                                );
                                            }
                                        }
                                    }
                                    failure = Some(PullFailure::from_error("activation", error));
                                }
                            }
                        }
                    }
                }
            }
        }

        if local_rollback_outcome.is_none() {
            if let Some(state) = rollback_state.as_mut() {
                if state
                    .in_flight
                    .as_ref()
                    .is_some_and(|entry| entry.permit_id == permit.permit_id)
                {
                    state.in_flight = None;
                    if let Err(error) = self.save_local_rollback_state(state).await {
                        tracing::warn!(%error, "failed to clear local rollback in-flight state");
                    }
                }
            }
        }

        if failure.is_none()
            && permit.action == GitOpsPullAction::Switch
            && matches!(health, Some(HealthVerdict::Healthy))
        {
            match crate::use_cases::boot_assessment::record_awaiting_reboot_and_reboot(
                &self.ctx,
                Some(&permit.permit_id),
                &permit.expected_closure,
                activated_previous_closure.as_deref(),
            )
            .await
            {
                Ok(true) => {
                    stage = "verification".into();
                }
                Ok(false) => {}
                Err(error) => failure = Some(PullFailure::from_error("activation", error)),
            }
        }

        let (status, final_stage, detail) = match failure {
            Some(failure) => (
                PullPermitExecutionStatus::Failed,
                failure.stage.to_string(),
                Some(format!("{}: {}", failure.code, failure.detail)),
            ),
            None => (
                PullPermitExecutionStatus::Succeeded,
                if stage == "verification" {
                    "completed".to_string()
                } else {
                    stage
                },
                None,
            ),
        };
        PullPermitExecutionRecord {
            permit_id: permit.permit_id.clone(),
            sequence: permit.sequence,
            action: permit.action,
            authority_epoch: permit.authority_epoch,
            plan_hash: permit.plan_hash.clone(),
            target_host: permit.target_host.clone(),
            expected_closure: permit.expected_closure.clone(),
            status,
            stage: final_stage,
            detail,
            health,
            findings,
            local_rollback: local_rollback_outcome,
            finished_at: now(),
            duration_ms: Some(elapsed_ms(started)),
        }
    }

    /// Handles a post-activation verdict. Only `Degraded` returned by an
    /// activation performed by this execution may trigger device-local
    /// rollback (ADR-098).
    async fn after_activation_verdict(
        &self,
        permit: &GitOpsPermit,
        action: GitOpsPullAction,
        previous_closure: Option<String>,
        verdict: HealthVerdict,
        rollback_enabled: bool,
        rollback_state: &mut Option<LocalRollbackState>,
    ) -> (Option<PullFailure>, Option<LocalRollbackOutcome>) {
        if !verdict.is_failure() {
            return (None, None);
        }
        let failure = PullFailure {
            stage: "health",
            code: "gitops.pull_health_failed".into(),
            detail: format!("health after activation: {:?}", verdict),
        };
        if rollback_enabled && matches!(action, GitOpsPullAction::Switch | GitOpsPullAction::Test) {
            let outcome = self
                .attempt_local_rollback(permit, action, previous_closure, &verdict, rollback_state)
                .await;
            return (Some(failure), Some(outcome));
        }
        (Some(failure), None)
    }

    async fn attempt_local_rollback(
        &self,
        permit: &GitOpsPermit,
        action: GitOpsPullAction,
        previous_closure: Option<String>,
        verdict: &HealthVerdict,
        rollback_state: &mut Option<LocalRollbackState>,
    ) -> LocalRollbackOutcome {
        if rollback_state.is_none() {
            *rollback_state = Some(LocalRollbackState::new());
        }
        let state = rollback_state.as_mut().expect("rollback state initialized");
        state.quarantine_closure(&permit.expected_closure);
        if state
            .in_flight
            .as_ref()
            .is_none_or(|entry| entry.permit_id != permit.permit_id)
        {
            state.in_flight = Some(LocalRollbackInFlight {
                permit_id: permit.permit_id.clone(),
                target_host: permit.target_host.clone(),
                action: permit.action,
                target_closure: permit.expected_closure.clone(),
                previous_closure: previous_closure.clone(),
                stage: LocalRollbackStage::RollingBack,
                health: Some(verdict.clone()),
                started_at: now(),
            });
        } else if let Some(entry) = state.in_flight.as_mut() {
            entry.stage = LocalRollbackStage::RollingBack;
            entry.health = Some(verdict.clone());
            if entry.previous_closure.is_none() {
                entry.previous_closure = previous_closure.clone();
            }
        }
        if let Err(error) = self.save_local_rollback_state(state).await {
            tracing::warn!(%error, "failed to persist local rollback stage");
        }

        let outcome = if let Some(previous) = previous_closure {
            let restore_action = if action == GitOpsPullAction::Test {
                "test"
            } else {
                "switch"
            };
            match self
                .execute_handler(
                    builtin::EXEC_ACTIVATE,
                    permit,
                    json!({
                        "host": permit.target_host,
                        "closure": previous,
                        "action": restore_action,
                        "verbose": false,
                    }),
                    "local-rollback",
                )
                .await
            {
                Ok(result) => match parse_health_verdict(&result, "local rollback") {
                    Ok(restored) if restored.is_failure() => LocalRollbackOutcome {
                        permit_id: permit.permit_id.clone(),
                        status: LocalRollbackStatus::RollbackUnhealthy,
                        previous_closure: Some(previous.clone()),
                        reason_code: Some(REASON_ROLLBACK_UNHEALTHY.into()),
                        detail: Some(format!("restored closure {previous} is still degraded")),
                        finished_at: now(),
                    },
                    Ok(_) => LocalRollbackOutcome {
                        permit_id: permit.permit_id.clone(),
                        status: LocalRollbackStatus::Succeeded,
                        previous_closure: Some(previous.clone()),
                        reason_code: None,
                        detail: None,
                        finished_at: now(),
                    },
                    Err(error) => LocalRollbackOutcome {
                        permit_id: permit.permit_id.clone(),
                        status: LocalRollbackStatus::Failed,
                        previous_closure: Some(previous.clone()),
                        reason_code: Some("gitops.local_rollback_failed".into()),
                        detail: Some(error.to_string()),
                        finished_at: now(),
                    },
                },
                Err(error) => LocalRollbackOutcome {
                    permit_id: permit.permit_id.clone(),
                    status: LocalRollbackStatus::Failed,
                    previous_closure: Some(previous.clone()),
                    reason_code: Some("gitops.local_rollback_failed".into()),
                    detail: Some(error.to_string()),
                    finished_at: now(),
                },
            }
        } else {
            LocalRollbackOutcome {
                permit_id: permit.permit_id.clone(),
                status: LocalRollbackStatus::Skipped,
                previous_closure: None,
                reason_code: Some(REASON_NO_PREVIOUS_CLOSURE.into()),
                detail: None,
                finished_at: now(),
            }
        };

        if let Some(state) = rollback_state.as_mut() {
            state.push_outcome(outcome.clone());
            if let Some(entry) = state.in_flight.as_mut() {
                if entry.permit_id == permit.permit_id {
                    entry.stage = LocalRollbackStage::Done;
                    entry.health = Some(verdict.clone());
                }
            }
            if let Err(error) = self.save_local_rollback_state(state).await {
                tracing::warn!(%error, "failed to persist local rollback outcome");
            }
        }
        self.emit_local_rollback(permit, &outcome);
        self.record_local_rollback_audit(permit, &outcome).await;
        outcome
    }

    /// Rollback preflight: when the permit pins a previous closure digest,
    /// ensure that closure is complete locally (delta-pulling from permitted
    /// sources when provided) before any profile switch. Failure never touches
    /// the current generation.
    async fn preflight_rollback_closure(&self, permit: &GitOpsPermit) -> Result<(), PullFailure> {
        if permit.expected_closure_digest.is_empty() || permit.expected_closure.is_empty() {
            return Ok(());
        }
        if !permit.store_sources.is_empty() {
            let idempotency_key =
                bounded_permit_key("gitops-permit-rollback-pull", &permit.permit_id);
            let args = store_pull_arguments(
                &permit.store_sources,
                &permit.expected_closure,
                &permit.expected_closure_digest,
                &idempotency_key,
            );
            return match self
                .execute_handler_with_key(
                    builtin::STORE_PULL,
                    permit,
                    args,
                    "rollback-pull",
                    &idempotency_key,
                )
                .await
            {
                Ok(result) => match verify_pulled_closure(
                    &result,
                    &permit.expected_closure,
                    &permit.expected_closure_digest,
                ) {
                    Ok(()) => Ok(()),
                    Err(error) => Err(PullFailure {
                        stage: "pull",
                        code: "gitops.pull_closure_unavailable".into(),
                        detail: format!(
                            "rollback closure {} verification failed: {}",
                            permit.expected_closure, error
                        ),
                    }),
                },
                Err(error) if matches!(error, NodError::Policy { .. }) => {
                    Err(PullFailure::from_error("policy", error))
                }
                Err(error) => Err(PullFailure {
                    stage: "pull",
                    code: "gitops.pull_closure_unavailable".into(),
                    detail: format!(
                        "rollback closure {} is unavailable: {}",
                        permit.expected_closure, error
                    ),
                }),
            };
        }
        // No sources supplied: verify the previous closure is already complete
        // and matches the pinned digest in the local store.
        let Some(service) = self.ctx.store_path_service_opt() else {
            return Err(PullFailure {
                stage: "pull",
                code: "gitops.pull_closure_unavailable".into(),
                detail: format!(
                    "rollback closure {} cannot be verified without a local store distribution service",
                    permit.expected_closure
                ),
            });
        };
        let summary = service
            .closure_summary(&permit.expected_closure)
            .await
            .map_err(|error| PullFailure {
                stage: "pull",
                code: "gitops.pull_closure_unavailable".into(),
                detail: format!(
                    "rollback closure {} is incomplete or missing: {}",
                    permit.expected_closure, error
                ),
            })?;
        let expected =
            nod_domain::artifact::ArtifactHash::parse_hex(&permit.expected_closure_digest)
                .map_err(|error| PullFailure {
                    stage: "pull",
                    code: "gitops.pull_closure_unavailable".into(),
                    detail: format!("rollback closure digest is invalid: {error}"),
                })?;
        if summary.closure_digest != expected {
            return Err(PullFailure {
                stage: "pull",
                code: "gitops.pull_closure_unavailable".into(),
                detail: format!(
                    "rollback closure {} digest {} does not match expected {}",
                    permit.expected_closure, summary.closure_digest, expected
                ),
            });
        }
        Ok(())
    }

    async fn acquire_closure(&self, permit: &GitOpsPermit) -> Result<(), PullFailure> {
        if permit.store_sources.is_empty() {
            return Err(PullFailure {
                stage: "pull",
                code: "gitops.pull_closure_unavailable".into(),
                detail: format!(
                    "permit carried no store source for expected closure {}",
                    permit.expected_closure
                ),
            });
        }
        let idempotency_key = bounded_permit_key("gitops-permit-pull", &permit.permit_id);
        let args = store_pull_arguments(
            &permit.store_sources,
            &permit.expected_closure,
            &permit.expected_closure_digest,
            &idempotency_key,
        );
        match self
            .execute_handler_with_key(builtin::STORE_PULL, permit, args, "pull", &idempotency_key)
            .await
        {
            Ok(result) => match verify_pulled_closure(
                &result,
                &permit.expected_closure,
                &permit.expected_closure_digest,
            ) {
                Ok(()) => Ok(()),
                Err(error) => Err(PullFailure {
                    stage: "pull",
                    code: "gitops.pull_closure_unavailable".into(),
                    detail: format!(
                        "store.pull did not deliver expected closure {}: {}",
                        permit.expected_closure, error
                    ),
                }),
            },
            Err(error) if matches!(error, NodError::Policy { .. }) => {
                Err(PullFailure::from_error("policy", error))
            }
            Err(error) => Err(PullFailure {
                stage: "pull",
                code: "gitops.pull_closure_unavailable".into(),
                detail: format!(
                    "no store source delivered expected closure {}: {}",
                    permit.expected_closure, error
                ),
            }),
        }
    }

    async fn current_closure(&self, permit: &GitOpsPermit) -> Option<String> {
        let result = self
            .execute_handler(
                builtin::EXEC_STATUS,
                permit,
                json!({ "kind": "current_closure", "host": permit.target_host }),
                "status",
            )
            .await
            .ok()?;
        result
            .get("current_closure")
            .and_then(|value| value.as_str())
            .map(str::to_string)
    }

    async fn observe_health(
        &self,
        permit: &GitOpsPermit,
    ) -> Result<(HealthVerdict, Vec<HealthFinding>), NodError> {
        let result = self
            .execute_handler(
                builtin::EXEC_HEALTH,
                permit,
                json!({ "host": permit.target_host }),
                "health",
            )
            .await?;
        let verdict = parse_health_verdict(&result, "exec.health")?;
        Ok((verdict, parse_findings(&result)))
    }

    async fn execute_handler(
        &self,
        capability: &str,
        permit: &GitOpsPermit,
        arguments: serde_json::Value,
        operation: &str,
    ) -> Result<serde_json::Value, NodError> {
        let key = format!("gitops-permit:{}:{operation}", permit.permit_id);
        self.execute_handler_with_key(capability, permit, arguments, operation, &key)
            .await
    }

    async fn execute_handler_with_key(
        &self,
        capability: &str,
        permit: &GitOpsPermit,
        arguments: serde_json::Value,
        operation: &str,
        idempotency_key: &str,
    ) -> Result<serde_json::Value, NodError> {
        let capability = NodeCapabilityId::parse(capability)
            .map_err(|error| NodError::config(error.to_string()))?;
        // Keep the capability journal key distinct from any artifact-service
        // journal key passed in arguments; both journals share the node's
        // operation-journal namespace.
        let request_key = format!("{idempotency_key}:request");
        let mut request = CapabilityRequest::new(capability, permit.target_host.clone(), arguments)
            .with_idempotency_key(request_key)
            .with_actor_chain(vec![Principal::node(permit.signer, permit.tenant.clone())])
            .with_plan_hash(Some(permit.plan_hash.clone()))
            .with_authority_epoch(Some(permit.authority_epoch));
        request.operation_id = format!("gitops-permit:{}:{operation}", permit.permit_id);
        let result = self.executor.execute_capability(request, None).await?;
        Ok(result.result)
    }

    fn emit_executed(&self, permit: &GitOpsPermit, record: &PullPermitExecutionRecord) {
        if let Some(sink) = self.ctx.event_sink() {
            sink.emit(Event::GitOpsPermitExecuted {
                permit_id: permit.permit_id.clone(),
                target: permit.target_host.clone(),
                action: permit.action.as_str().to_string(),
                sequence: permit.sequence,
                authority_epoch: permit.authority_epoch,
                plan_hash: permit.plan_hash.clone(),
                ok: record.status == PullPermitExecutionStatus::Succeeded,
                detail: record
                    .detail
                    .clone()
                    .or_else(|| (record.stage != "completed").then(|| record.stage.clone())),
                verdict: record
                    .health
                    .as_ref()
                    .map(|verdict| verdict.label().to_string()),
            });
        }
    }

    fn emit_local_rollback(&self, permit: &GitOpsPermit, outcome: &LocalRollbackOutcome) {
        if let Some(sink) = self.ctx.event_sink() {
            sink.emit(Event::PullLocalRollback {
                permit_id: permit.permit_id.clone(),
                target: permit.target_host.clone(),
                outcome: outcome.status.as_str().to_string(),
                reason_code: outcome.reason_code.clone(),
            });
        }
    }

    async fn record_local_rollback_audit(
        &self,
        permit: &GitOpsPermit,
        outcome: &LocalRollbackOutcome,
    ) {
        let Ok(store) = self.ctx.audit_store() else {
            return;
        };
        let mut detail = format!(
            "gitops local rollback permit={} outcome={} previous={}",
            permit.permit_id,
            outcome.status.as_str(),
            outcome.previous_closure.as_deref().unwrap_or("none")
        );
        if let Some(reason) = &outcome.reason_code {
            detail.push_str(&format!(" reason={reason}"));
        }
        if let Some(outcome_detail) = &outcome.detail {
            detail.push_str(&format!(" detail={outcome_detail}"));
        }
        let entry = AuditEntry::new(
            &permit.target_host,
            AuditOperation::rollback(),
            outcome.status.as_str(),
        )
        .with_actor_chain(vec![Principal::node(permit.signer, permit.tenant.clone())])
        .with_plan_hash(permit.plan_hash.clone())
        .with_capability("gitops.pull")
        .with_detail(detail);
        if let Err(error) = store.record(entry).await {
            tracing::warn!(%error, "failed to record local rollback audit entry");
        }
    }

    async fn record_audit(&self, permit: &GitOpsPermit, record: &PullPermitExecutionRecord) {
        let Ok(store) = self.ctx.audit_store() else {
            return;
        };
        let operation = if permit.action == GitOpsPullAction::Rollback {
            AuditOperation::rollback()
        } else {
            AuditOperation::deploy()
        };
        let outcome = match record.status {
            PullPermitExecutionStatus::Succeeded => "completed",
            PullPermitExecutionStatus::Failed => "failed",
        };
        let mut detail = format!(
            "gitops pull permit={} sequence={} epoch={} action={} stage={}",
            permit.permit_id,
            permit.sequence,
            permit.authority_epoch,
            permit.action.as_str(),
            record.stage
        );
        if let Some(error) = &record.detail {
            detail.push_str(&format!(" detail={error}"));
        }
        let entry = AuditEntry::new(&permit.target_host, operation, outcome)
            .with_actor_chain(vec![Principal::node(permit.signer, permit.tenant.clone())])
            .with_plan_hash(permit.plan_hash.clone())
            .with_capability("gitops.pull")
            .with_detail(detail);
        if let Err(error) = store.record(entry).await {
            tracing::warn!(%error, "failed to record pull permit audit entry");
        }
    }
}

fn parse_findings(result: &serde_json::Value) -> Vec<HealthFinding> {
    result
        .get("findings")
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<HealthFinding>>(value).ok())
        .unwrap_or_default()
}

fn parse_health_verdict(
    result: &serde_json::Value,
    source: &str,
) -> Result<HealthVerdict, NodError> {
    let health = result.get("health").cloned().ok_or_else(|| {
        NodError::capability(
            "capability.precondition",
            format!("{source} returned no health verdict"),
        )
    })?;
    serde_json::from_value::<HealthVerdict>(health).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("{source} returned an invalid verdict: {error}"),
        )
    })
}

fn store_pull_arguments(
    sources: &[nod_domain::permit::StoreClosureSource],
    root: &str,
    digest: &str,
    idempotency_key: &str,
) -> serde_json::Value {
    json!({
        "sources": sources
            .iter()
            .map(|source| json!({
                "node_id": source.node_id.to_hex(),
                "ticket": source.source_ticket,
            }))
            .collect::<Vec<_>>(),
        "root": root,
        "closure_digest": digest,
        "idempotency_key": idempotency_key,
    })
}

fn bounded_permit_key(prefix: &str, permit_id: &str) -> String {
    let key = format!("{prefix}:{permit_id}");
    if key.len() <= 256 {
        key
    } else {
        let digest = nod_domain::artifact::ArtifactHash::of_bytes(permit_id.as_bytes());
        format!("{prefix}:{}", digest.to_hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use nod_domain::capability::NodeDescriptor;
    use nod_domain::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::{BuilderHost, HostEntity};
    use nod_domain::identity::{NodeId, NodeKeypair, Nonce, Signature};
    use nod_domain::node_config::{
        AuthorityConfig, AuthorityKind, GitOpsConfig, GitOpsPullConfig, NodeConfig,
    };
    use nod_domain::permit::{GitOpsPermit, StoreClosureSource};
    use nod_domain::ports::audit_store::AuditStorePort;
    use nod_domain::ports::capability_executor::{CapabilityProgressCallback, CapabilityResult};
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::events::EventSink;
    use nod_domain::ports::local_rollback::LocalRollbackStatePort;
    use nod_domain::ports::release_authorization::ReleaseAuthorizationStatePort;
    use nod_domain::release_authorization::{
        AuthorizationEntry, ReleaseAuthorization, ReleaseAuthorizationState,
    };
    use nod_domain::time::from_unix_secs;

    #[derive(Default)]
    struct MemoryPermitStore {
        state: Mutex<Option<PullPermitState>>,
    }

    #[async_trait]
    impl PullPermitStatePort for MemoryPermitStore {
        async fn load(&self) -> Result<Option<PullPermitState>, NodError> {
            Ok(self.state.lock().await.clone())
        }
        async fn save(&self, state: &PullPermitState) -> Result<(), NodError> {
            *self.state.lock().await = Some(state.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemoryLocalRollbackStore {
        state: Mutex<Option<LocalRollbackState>>,
    }

    impl MemoryLocalRollbackStore {
        async fn seed(&self, state: LocalRollbackState) {
            *self.state.lock().await = Some(state);
        }

        async fn snapshot(&self) -> Option<LocalRollbackState> {
            self.state.lock().await.clone()
        }
    }

    #[async_trait]
    impl LocalRollbackStatePort for MemoryLocalRollbackStore {
        async fn load(&self) -> Result<Option<LocalRollbackState>, NodError> {
            Ok(self.state.lock().await.clone())
        }
        async fn save(&self, state: &LocalRollbackState) -> Result<(), NodError> {
            state.validate()?;
            *self.state.lock().await = Some(state.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingEvents {
        events: StdMutex<Vec<Event>>,
    }

    impl EventSink for RecordingEvents {
        fn emit(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[derive(Default)]
    struct RecordingAudit {
        entries: StdMutex<Vec<AuditEntry>>,
    }

    #[async_trait]
    impl AuditStorePort for RecordingAudit {
        async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }
        async fn entries(
            &self,
            _host: Option<String>,
            _limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            Ok(self.entries.lock().unwrap().clone())
        }
    }

    struct NoopEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoopEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(Vec::new())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn resolve_closures(
            &self,
            _: &Path,
            _: &[ClosureRequest],
            _: bool,
        ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
            Ok(Vec::new())
        }
        async fn realize_closures<'a>(
            &self,
            _: &Path,
            _: &[ClosureRequest],
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
            Ok(Vec::new())
        }
    }

    struct NoopDeployer;

    #[async_trait]
    impl DeployerPort for NoopDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &Path,
            _: &str,
            _: bool,
        ) -> Result<DeploymentReport, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Err(NodError::internal("not used"))
        }
    }

    struct FakeExecutor {
        calls: StdMutex<Vec<CapabilityRequest>>,
        pull_results: StdMutex<VecDeque<Result<serde_json::Value, NodError>>>,
        activate_healths: StdMutex<VecDeque<HealthVerdict>>,
        activate_error: StdMutex<Option<NodError>>,
        rollback_error: StdMutex<Option<NodError>>,
        health: StdMutex<HealthVerdict>,
        current_closure: StdMutex<Option<String>>,
    }

    impl FakeExecutor {
        fn new() -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
                pull_results: StdMutex::new(VecDeque::new()),
                activate_healths: StdMutex::new(VecDeque::new()),
                activate_error: StdMutex::new(None),
                rollback_error: StdMutex::new(None),
                health: StdMutex::new(HealthVerdict::Healthy),
                current_closure: StdMutex::new(Some("/nix/store/old".into())),
            }
        }

        fn push_pull(&self, result: Result<serde_json::Value, NodError>) {
            self.pull_results.lock().unwrap().push_back(result);
        }

        fn push_activate_health(&self, verdict: HealthVerdict) {
            self.activate_healths.lock().unwrap().push_back(verdict);
        }

        fn calls(&self) -> Vec<CapabilityRequest> {
            self.calls.lock().unwrap().clone()
        }

        fn capabilities(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .map(|request| request.capability.as_str().to_string())
                .collect()
        }
    }

    #[async_trait]
    impl CapabilityExecutorPort for FakeExecutor {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.calls.lock().unwrap().push(request.clone());
            let result = match request.capability.as_str() {
                builtin::STORE_PULL => self
                    .pull_results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| {
                        Err(NodError::capability(
                            "capability.unavailable",
                            "no scripted pull result",
                        ))
                    })?,
                builtin::EXEC_STATUS => {
                    let kind = request
                        .arguments
                        .get("kind")
                        .and_then(serde_json::Value::as_str);
                    if kind == Some("current_closure") {
                        json!({
                            "current_closure": self.current_closure.lock().unwrap().clone(),
                        })
                    } else {
                        json!({})
                    }
                }
                builtin::EXEC_ACTIVATE => {
                    if let Some(error) = self.activate_error.lock().unwrap().clone() {
                        return Err(error);
                    }
                    let verdict = self
                        .activate_healths
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| self.health.lock().unwrap().clone());
                    if let Some(closure) = request
                        .arguments
                        .get("closure")
                        .and_then(serde_json::Value::as_str)
                    {
                        *self.current_closure.lock().unwrap() = Some(closure.to_string());
                    }
                    json!({ "health": verdict, "findings": [] })
                }
                builtin::EXEC_HEALTH => {
                    json!({ "health": self.health.lock().unwrap().clone(), "findings": [] })
                }
                builtin::EXEC_ROLLBACK => {
                    if let Some(error) = self.rollback_error.lock().unwrap().clone() {
                        return Err(error);
                    }
                    json!({ "rolled_back": true })
                }
                other => {
                    return Err(NodError::capability(
                        "capability.unavailable",
                        format!("unexpected capability {other}"),
                    ))
                }
            };
            Ok(CapabilityResult {
                result,
                duration_ms: Some(1),
            })
        }

        fn descriptor(&self) -> NodeDescriptor {
            NodeDescriptor::default()
        }
    }

    fn target_config(trusted: &[NodeId]) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.store.trust.trusted_nodes = trusted.to_vec();
        config.gitops = Some(GitOpsConfig {
            pull: GitOpsPullConfig {
                enabled: true,
                actions: vec![GitOpsPullAction::Switch, GitOpsPullAction::Rollback],
                local_rollback: Some(false),
            },
            ..Default::default()
        });
        config.authority = Some(AuthorityConfig {
            kind: AuthorityKind::LocalGitops,
            coordinator_node_id: None,
            tenant: None,
            authorization_keys: Vec::new(),
            max_validity_days: None,
        });
        config
    }

    #[allow(clippy::too_many_arguments)]
    fn permit_by(
        authority: &NodeKeypair,
        permit_id: &str,
        action: GitOpsPullAction,
        expected: &str,
        sources: Vec<StoreClosureSource>,
        sequence: u64,
        issued_at: u64,
        expires_at: u64,
    ) -> GitOpsPermit {
        let mut permit = GitOpsPermit {
            permit_id: permit_id.into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "target-a".into(),
            action,
            expected_closure: expected.into(),
            expected_closure_digest: if action == GitOpsPullAction::Rollback {
                String::new()
            } else {
                "a".repeat(64)
            },
            store_sources: sources,
            release_authorization: None,
            authority_epoch: 1,
            sequence,
            tenant: Some("vm".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(issued_at),
            expires_at: from_unix_secs(expires_at),
            nonce: Nonce::from_bytes([sequence as u8; 32]),
            signer: authority.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        permit.sign(authority).unwrap();
        permit
    }

    fn source(node: &NodeKeypair, ticket: &str) -> StoreClosureSource {
        StoreClosureSource {
            node_id: node.node_id(),
            source_ticket: ticket.into(),
        }
    }

    fn pull_report(root: &str) -> serde_json::Value {
        json!({ "root": root, "closure_digest": "a".repeat(64) })
    }

    async fn queued_worker(
        config: NodeConfig,
        permits: Vec<GitOpsPermit>,
        actions: Vec<GitOpsPullAction>,
        executor: Arc<FakeExecutor>,
    ) -> (
        Arc<PullPermitWorker>,
        Arc<MemoryPermitStore>,
        Arc<RecordingEvents>,
        Arc<RecordingAudit>,
    ) {
        queued_worker_inner(config, permits, actions, executor, None).await
    }

    async fn queued_worker_with_rollback(
        config: NodeConfig,
        permits: Vec<GitOpsPermit>,
        actions: Vec<GitOpsPullAction>,
        executor: Arc<FakeExecutor>,
        rollback_store: Arc<MemoryLocalRollbackStore>,
    ) -> (
        Arc<PullPermitWorker>,
        Arc<MemoryPermitStore>,
        Arc<RecordingEvents>,
        Arc<RecordingAudit>,
    ) {
        queued_worker_inner(config, permits, actions, executor, Some(rollback_store)).await
    }

    async fn queued_worker_inner(
        config: NodeConfig,
        permits: Vec<GitOpsPermit>,
        actions: Vec<GitOpsPullAction>,
        executor: Arc<FakeExecutor>,
        rollback_store: Option<Arc<MemoryLocalRollbackStore>>,
    ) -> (
        Arc<PullPermitWorker>,
        Arc<MemoryPermitStore>,
        Arc<RecordingEvents>,
        Arc<RecordingAudit>,
    ) {
        let store = Arc::new(MemoryPermitStore::default());
        let mut state = PullPermitState::new("target-a");
        let now = now();
        for permit in permits {
            state.check_acceptance(&permit).unwrap();
            state.accept(permit, now);
        }
        if state.last_sequence > 0 {
            store.save(&state).await.unwrap();
        }
        let events = Arc::new(RecordingEvents::default());
        let audit = Arc::new(RecordingAudit::default());
        let mut ctx = AppContext::new(
            Arc::new(NoopEvaluator),
            Arc::new(NoopDeployer),
            Arc::new(NoopDeployer),
        )
        .with_node_config(config)
        .with_event_sink(events.clone())
        .with_audit_store(audit.clone());
        if let Some(rollback_store) = rollback_store {
            ctx = ctx.with_local_rollback_state(rollback_store);
        }
        let ctx = Arc::new(ctx);
        let runtime = PullPermitRuntime::new(store.clone(), "target-a", actions);
        let worker = Arc::new(PullPermitWorker::new(ctx, runtime, executor));
        (worker, store, events, audit)
    }

    #[derive(Default)]
    struct MemoryReleaseAuthorizationStore {
        state: Mutex<Option<ReleaseAuthorizationState>>,
    }

    #[async_trait]
    impl ReleaseAuthorizationStatePort for MemoryReleaseAuthorizationStore {
        async fn load(&self) -> Result<Option<ReleaseAuthorizationState>, NodError> {
            Ok(self.state.lock().await.clone())
        }
        async fn save(&self, state: &ReleaseAuthorizationState) -> Result<(), NodError> {
            *self.state.lock().await = Some(state.clone());
            Ok(())
        }
    }

    fn customer_target_config(coordinator: &NodeKeypair, keys: &[&NodeKeypair]) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.trust.tenant = Some("vm".into());
        config.trust.trust_domain = Some("default".into());
        config.identity.node_id =
            Some(NodeKeypair::from_secret_bytes([240; 32]).node_id().to_hex());
        config.gitops = Some(GitOpsConfig {
            pull: GitOpsPullConfig {
                enabled: true,
                actions: vec![GitOpsPullAction::Switch],
                local_rollback: Some(false),
            },
            ..Default::default()
        });
        config.authority = Some(AuthorityConfig {
            kind: AuthorityKind::CustomerHeld,
            coordinator_node_id: Some(coordinator.node_id().to_hex()),
            tenant: None,
            authorization_keys: keys.iter().map(|key| key.node_id().to_hex()).collect(),
            max_validity_days: Some(30),
        });
        config
    }

    #[allow(clippy::too_many_arguments)]
    fn customer_authorization(
        signer: &NodeKeypair,
        release: u64,
        closure: &str,
        issued: u64,
        expires: u64,
    ) -> ReleaseAuthorization {
        let mut authorization = ReleaseAuthorization {
            schema_version: 1,
            authorization_id: format!("auth-{release}"),
            nonce: Nonce::from_bytes([release as u8; 32]),
            release,
            revision: "abc".into(),
            tenant: Some("vm".into()),
            trust_domain: Some("default".into()),
            entries: vec![AuthorizationEntry {
                target_host: "target-a".into(),
                closure: closure.into(),
                closure_digest: "a".repeat(64),
            }],
            actions: vec![GitOpsPullAction::Switch],
            issued_at: from_unix_secs(issued),
            expires_at: from_unix_secs(expires),
            signatures: Vec::new(),
        };
        authorization.sign(signer).unwrap();
        authorization
    }

    #[allow(clippy::too_many_arguments)]
    fn customer_permit(
        coordinator: &NodeKeypair,
        publisher: &NodeKeypair,
        permit_id: &str,
        sequence: u64,
        authorization: Option<ReleaseAuthorization>,
        expected: &str,
        issued: u64,
        expires: u64,
    ) -> GitOpsPermit {
        let mut permit = GitOpsPermit {
            permit_id: permit_id.into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "target-a".into(),
            action: GitOpsPullAction::Switch,
            expected_closure: expected.into(),
            expected_closure_digest: "a".repeat(64),
            store_sources: vec![source(publisher, "nod-iroh:v1:publisher")],
            release_authorization: authorization,
            authority_epoch: 1,
            sequence,
            tenant: Some("vm".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(issued),
            expires_at: from_unix_secs(expires),
            nonce: Nonce::from_bytes([sequence as u8; 32]),
            signer: coordinator.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        permit.sign(coordinator).unwrap();
        permit
    }

    fn record_customer_acceptance(
        state: &mut ReleaseAuthorizationState,
        authorization: &ReleaseAuthorization,
        config: &NodeConfig,
        permit_id: &str,
        at: u64,
    ) {
        let policy = ReleaseAuthorizationService::policy_for_config(
            config,
            Some("vm".into()),
            Some("default".into()),
        )
        .unwrap();
        let verified = authorization
            .verify_document(&policy, from_unix_secs(at))
            .unwrap();
        let binding = authorization.binding_for("target-a").unwrap();
        state.record_acceptance(authorization, &verified, binding, from_unix_secs(at));
        state
            .queue_authorization(permit_id, authorization, from_unix_secs(at))
            .unwrap();
    }

    async fn queued_customer_worker(
        config: NodeConfig,
        permits: Vec<GitOpsPermit>,
        auth_state: ReleaseAuthorizationState,
        executor: Arc<FakeExecutor>,
    ) -> (
        Arc<PullPermitWorker>,
        Arc<MemoryPermitStore>,
        Arc<MemoryReleaseAuthorizationStore>,
        Arc<RecordingAudit>,
    ) {
        let store = Arc::new(MemoryPermitStore::default());
        let mut state = PullPermitState::new("target-a");
        for permit in permits {
            state.check_acceptance(&permit).unwrap();
            state.accept(
                crate::release_authorization::strip_authorization(&permit),
                now(),
            );
        }
        store.save(&state).await.unwrap();
        let authorizations = Arc::new(MemoryReleaseAuthorizationStore::default());
        *authorizations.state.lock().await = Some(auth_state);
        let audit = Arc::new(RecordingAudit::default());
        let ctx = AppContext::new(
            Arc::new(NoopEvaluator),
            Arc::new(NoopDeployer),
            Arc::new(NoopDeployer),
        )
        .with_node_config(config)
        .with_event_sink(Arc::new(RecordingEvents::default()))
        .with_audit_store(audit.clone());
        let runtime =
            PullPermitRuntime::new(store.clone(), "target-a", vec![GitOpsPullAction::Switch]);
        runtime.bind_release_authorization(Arc::new(ReleaseAuthorizationService::new(
            authorizations.clone(),
            "target-a",
        )));
        let worker = Arc::new(PullPermitWorker::new(Arc::new(ctx), runtime, executor));
        (worker, store, authorizations, audit)
    }

    #[tokio::test]
    async fn customer_held_worker_rechecks_expiry_downgrade_removed_key_and_legacy_missing() {
        let coordinator = NodeKeypair::from_secret_bytes([201; 32]);
        let primary = NodeKeypair::from_secret_bytes([202; 32]);
        let backup = NodeKeypair::from_secret_bytes([203; 32]);
        let publisher = NodeKeypair::from_secret_bytes([204; 32]);
        let expected = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
        let now_secs = now().timestamp() as u64;

        // Legacy pending permit without authorization fails authorization.missing.
        {
            let config = customer_target_config(&coordinator, &[&primary, &backup]);
            let permit = customer_permit(
                &coordinator,
                &publisher,
                "p-legacy",
                1,
                None,
                expected,
                now_secs - 5,
                now_secs + 300,
            );
            let auth_state = ReleaseAuthorizationState::new("target-a", now());
            let executor = Arc::new(FakeExecutor::new());
            let (worker, store, _, _) =
                queued_customer_worker(config, vec![permit], auth_state, executor.clone()).await;
            assert_eq!(worker.process_pending().await.unwrap(), 1);
            let state = store.load().await.unwrap().unwrap();
            assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
            assert_eq!(state.results[0].stage, "authorization");
            assert!(state.results[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("authorization.missing"));
            assert!(executor.calls().is_empty());
        }

        // Authorization expires while queued: worker fails before preflight.
        {
            let config = customer_target_config(&coordinator, &[&primary, &backup]);
            let issued = now_secs - 2 * 86_400;
            let expires = now_secs - 60;
            let auth = customer_authorization(&primary, 1, expected, issued, expires);
            let permit = customer_permit(
                &coordinator,
                &publisher,
                "p-expired",
                1,
                Some(auth.clone()),
                expected,
                now_secs - 5,
                now_secs + 300,
            );
            let mut auth_state = ReleaseAuthorizationState::new("target-a", now());
            record_customer_acceptance(&mut auth_state, &auth, &config, "p-expired", issued + 10);
            let executor = Arc::new(FakeExecutor::new());
            let (worker, store, _, _) =
                queued_customer_worker(config, vec![permit], auth_state, executor.clone()).await;
            assert_eq!(worker.process_pending().await.unwrap(), 1);
            let state = store.load().await.unwrap().unwrap();
            assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
            assert_eq!(state.results[0].stage, "authorization");
            assert!(state.results[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("authorization.expired"));
            assert!(executor.calls().is_empty());
        }

        // Queued lower release fails release_downgrade against the persisted floor.
        {
            let config = customer_target_config(&coordinator, &[&primary, &backup]);
            let old = customer_authorization(
                &primary,
                1,
                expected,
                now_secs - 10,
                now_secs - 10 + 30 * 86_400,
            );
            let newer = customer_authorization(
                &primary,
                2,
                expected,
                now_secs - 10,
                now_secs - 10 + 30 * 86_400,
            );
            let permit = customer_permit(
                &coordinator,
                &publisher,
                "p-old",
                1,
                Some(old.clone()),
                expected,
                now_secs - 5,
                now_secs + 300,
            );
            let mut auth_state = ReleaseAuthorizationState::new("target-a", now());
            record_customer_acceptance(&mut auth_state, &newer, &config, "p-new", now_secs);
            auth_state
                .queue_authorization("p-old", &old, now())
                .unwrap();
            let executor = Arc::new(FakeExecutor::new());
            let (worker, store, _, _) =
                queued_customer_worker(config, vec![permit], auth_state, executor.clone()).await;
            assert_eq!(worker.process_pending().await.unwrap(), 1);
            let state = store.load().await.unwrap().unwrap();
            assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
            assert_eq!(state.results[0].stage, "authorization");
            assert!(state.results[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("authorization.release_downgrade"));
            assert!(executor.calls().is_empty());
        }

        // A key removed from config fails signer_unauthorized at worker recheck.
        {
            let seed_config = customer_target_config(&coordinator, &[&primary, &backup]);
            let worker_config = customer_target_config(&coordinator, &[&backup]);
            let auth = customer_authorization(
                &primary,
                1,
                expected,
                now_secs - 10,
                now_secs - 10 + 30 * 86_400,
            );
            let permit = customer_permit(
                &coordinator,
                &publisher,
                "p-removed",
                1,
                Some(auth.clone()),
                expected,
                now_secs - 5,
                now_secs + 300,
            );
            let mut auth_state = ReleaseAuthorizationState::new("target-a", now());
            record_customer_acceptance(&mut auth_state, &auth, &seed_config, "p-removed", now_secs);
            let executor = Arc::new(FakeExecutor::new());
            let (worker, store, _, _) =
                queued_customer_worker(worker_config, vec![permit], auth_state, executor.clone())
                    .await;
            assert_eq!(worker.process_pending().await.unwrap(), 1);
            let state = store.load().await.unwrap().unwrap();
            assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
            assert_eq!(state.results[0].stage, "authorization");
            assert!(state.results[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("authorization.signer_unauthorized"));
            assert!(executor.calls().is_empty());
        }

        // Valid re-attached authorization still executes; queued entry is removed.
        {
            let config = customer_target_config(&coordinator, &[&primary, &backup]);
            let auth = customer_authorization(
                &primary,
                1,
                expected,
                now_secs - 10,
                now_secs - 10 + 30 * 86_400,
            );
            let permit = customer_permit(
                &coordinator,
                &publisher,
                "p-valid",
                1,
                Some(auth.clone()),
                expected,
                now_secs - 5,
                now_secs + 300,
            );
            let mut auth_state = ReleaseAuthorizationState::new("target-a", now());
            record_customer_acceptance(&mut auth_state, &auth, &config, "p-valid", now_secs);
            let executor = Arc::new(FakeExecutor::new());
            executor.push_pull(Ok(pull_report(expected)));
            let (worker, store, authorizations, _) =
                queued_customer_worker(config, vec![permit], auth_state, executor.clone()).await;
            assert_eq!(worker.process_pending().await.unwrap(), 1);
            let state = store.load().await.unwrap().unwrap();
            assert_eq!(
                state.results[0].status,
                PullPermitExecutionStatus::Succeeded
            );
            assert!(executor
                .capabilities()
                .iter()
                .any(|cap| cap == builtin::EXEC_ACTIVATE));
            let auth_state = authorizations.state.lock().await.clone().unwrap();
            assert!(auth_state.queued.is_empty());
        }
    }

    #[test]
    fn pull_runtime_status_is_serializable_and_empty_by_default() {
        let runtime = PullPermitRuntime::new(
            Arc::new(MemoryPermitStore::default()),
            "target-a",
            vec![GitOpsPullAction::Switch],
        );
        assert!(runtime.action_allowed(GitOpsPullAction::Switch));
        assert!(!runtime.action_allowed(GitOpsPullAction::Rollback));
        assert_eq!(runtime.target_host(), "target-a");
    }

    #[tokio::test]
    async fn runtime_status_reads_empty_state_and_validates_target_binding() {
        let store = Arc::new(MemoryPermitStore::default());
        let runtime =
            PullPermitRuntime::new(store.clone(), "target-a", vec![GitOpsPullAction::Switch]);
        let status = runtime.status().await.unwrap();
        assert!(status.enabled);
        assert_eq!(status.target_host.as_deref(), Some("target-a"));
        assert!(status.pending.is_empty());
        assert!(store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn worker_pulls_verifies_activates_health_and_records_state_events_audit() {
        let authority = NodeKeypair::from_secret_bytes([70; 32]);
        let publisher = NodeKeypair::from_secret_bytes([71; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-target");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        let permit = permit_by(
            &authority,
            "p-1",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, events, audit) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit.clone()],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        let processed = worker.process_pending().await.unwrap();
        assert_eq!(processed, 1);
        let calls = executor.calls();
        let caps = executor.capabilities();
        assert_eq!(caps.first().map(String::as_str), Some(builtin::STORE_PULL));
        assert!(
            caps.contains(&builtin::EXEC_ACTIVATE.to_string()),
            "{caps:?}"
        );
        assert!(
            !caps.contains(&builtin::EXEC_HEALTH.to_string()),
            "activation verdict must be used instead of a second health call: {caps:?}"
        );
        let pull = calls
            .iter()
            .find(|request| request.capability.as_str() == builtin::STORE_PULL)
            .unwrap();
        assert_eq!(
            pull.actor_chain.last().unwrap().display_id(),
            format!("node:{}", authority.node_id())
        );
        assert_eq!(pull.plan_hash.as_deref(), Some(permit.plan_hash.as_str()));
        assert_eq!(pull.authority_epoch, Some(1));
        assert_eq!(
            pull.arguments["sources"][0]["node_id"],
            publisher.node_id().to_hex()
        );
        assert_eq!(
            pull.arguments["sources"][0]["ticket"],
            "nod-iroh:v1:publisher"
        );
        assert_eq!(pull.arguments["root"], expected);
        assert_eq!(pull.arguments["closure_digest"], "a".repeat(64));
        assert_eq!(pull.arguments["idempotency_key"], "gitops-permit-pull:p-1");
        assert_eq!(pull.idempotency_key, "gitops-permit-pull:p-1:request");
        assert!(pull.idempotency_key.len() < 100);
        let activate = calls
            .iter()
            .find(|request| request.capability.as_str() == builtin::EXEC_ACTIVATE)
            .unwrap();
        assert_eq!(activate.arguments["closure"], expected);
        assert_eq!(activate.arguments["action"], "switch");
        {
            let state = store.load().await.unwrap().unwrap();
            assert!(state.pending.is_empty());
            assert_eq!(state.executed_permit_ids, vec!["p-1".to_string()]);
            let result = &state.results[0];
            assert_eq!(result.status, PullPermitExecutionStatus::Succeeded);
            assert_eq!(result.stage, "completed");
            assert_eq!(result.health, Some(HealthVerdict::Healthy));
        }
        let recorded = events.events.lock().unwrap();
        assert!(recorded.iter().any(|event| matches!(
            event,
            Event::GitOpsPermitExecuted { permit_id, ok: true, .. } if permit_id == "p-1"
        )));
        let audit_entries = audit.entries.lock().unwrap();
        assert_eq!(audit_entries.len(), 1);
        assert_eq!(audit_entries[0].operation, AuditOperation::deploy());
        assert_eq!(
            audit_entries[0].plan_hash.as_deref(),
            Some(permit.plan_hash.as_str())
        );
        assert_eq!(
            audit_entries[0].actor_chain.last().unwrap().display_id(),
            format!("node:{}", authority.node_id())
        );
    }

    #[tokio::test]
    async fn worker_source_fallback_skips_untrusted_and_retries_later_sources() {
        let authority = NodeKeypair::from_secret_bytes([72; 32]);
        let untrusted = NodeKeypair::from_secret_bytes([73; 32]);
        let failing = NodeKeypair::from_secret_bytes([74; 32]);
        let good = NodeKeypair::from_secret_bytes([75; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-fallback");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        let permit = permit_by(
            &authority,
            "p-fallback",
            GitOpsPullAction::Switch,
            &expected,
            vec![
                source(&untrusted, "nod-iroh:v1:untrusted"),
                source(&failing, "nod-iroh:v1:failing"),
                source(&good, "nod-iroh:v1:good"),
            ],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[failing.node_id(), good.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let pulls: Vec<_> = executor
            .calls()
            .into_iter()
            .filter(|request| request.capability.as_str() == builtin::STORE_PULL)
            .collect();
        assert_eq!(
            pulls.len(),
            1,
            "ordered fallback sources are delegated to one store.pull call"
        );
        let sources = pulls[0].arguments["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0]["ticket"], "nod-iroh:v1:untrusted");
        assert_eq!(sources[1]["ticket"], "nod-iroh:v1:failing");
        assert_eq!(sources[2]["ticket"], "nod-iroh:v1:good");
        assert_eq!(pulls[0].arguments["root"], expected);
        assert_eq!(pulls[0].arguments["closure_digest"], "a".repeat(64));
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(
            state.results[0].status,
            PullPermitExecutionStatus::Succeeded
        );
    }

    #[tokio::test]
    async fn worker_never_activates_without_verified_closure() {
        let authority = NodeKeypair::from_secret_bytes([76; 32]);
        let publisher = NodeKeypair::from_secret_bytes([77; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-expected");
        let wrong = format!("/nix/store/{}", "1".repeat(32) + "-wrong");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&wrong)));
        let permit = permit_by(
            &authority,
            "p-wrong",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(!executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_ACTIVATE));
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "pull");
        assert!(state.results[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("expected"));
    }

    #[tokio::test]
    async fn worker_policy_denial_fails_before_activation() {
        let authority = NodeKeypair::from_secret_bytes([78; 32]);
        let publisher = NodeKeypair::from_secret_bytes([79; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-denied");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Err(NodError::policy(
            "policy.denied",
            "node is not allowed to pull",
            false,
        )));
        let permit = permit_by(
            &authority,
            "p-denied",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(!executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_ACTIVATE));
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "policy");
    }

    #[tokio::test]
    async fn worker_rollback_executes_local_rollback_and_health() {
        let authority = NodeKeypair::from_secret_bytes([80; 32]);
        let executor = Arc::new(FakeExecutor::new());
        let permit = permit_by(
            &authority,
            "p-rollback",
            GitOpsPullAction::Rollback,
            "",
            Vec::new(),
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, audit) = queued_worker(
            target_config(&[]),
            vec![permit],
            vec![GitOpsPullAction::Rollback],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let caps = executor.capabilities();
        assert_eq!(
            caps,
            vec![
                builtin::EXEC_ROLLBACK.to_string(),
                builtin::EXEC_HEALTH.to_string()
            ]
        );
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(
            state.results[0].status,
            PullPermitExecutionStatus::Succeeded
        );
        assert_eq!(
            audit.entries.lock().unwrap()[0].operation,
            AuditOperation::rollback()
        );
    }

    #[tokio::test]
    async fn worker_rollback_preflight_delta_pulls_previous_closure_before_rollback() {
        let authority = NodeKeypair::from_secret_bytes([87; 32]);
        let publisher = NodeKeypair::from_secret_bytes([88; 32]);
        let previous = format!("/nix/store/{}", "0".repeat(32) + "-previous");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&previous)));
        let mut permit = permit_by(
            &authority,
            "p-rollback-pull",
            GitOpsPullAction::Rollback,
            &previous,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        permit.expected_closure_digest = "a".repeat(64);
        permit.sign(&authority).unwrap();
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Rollback],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let caps = executor.capabilities();
        assert_eq!(
            caps,
            vec![
                builtin::EXEC_STATUS.to_string(),
                builtin::STORE_PULL.to_string(),
                builtin::EXEC_ROLLBACK.to_string(),
                builtin::EXEC_HEALTH.to_string()
            ]
        );
        let calls = executor.calls();
        let pull = calls
            .iter()
            .find(|request| request.capability.as_str() == builtin::STORE_PULL)
            .unwrap();
        assert_eq!(pull.arguments["root"], previous);
        assert_eq!(pull.arguments["closure_digest"], "a".repeat(64));
        assert_eq!(
            pull.arguments["sources"][0]["ticket"],
            "nod-iroh:v1:publisher"
        );
        assert_eq!(
            pull.arguments["idempotency_key"],
            "gitops-permit-rollback-pull:p-rollback-pull"
        );
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(
            state.results[0].status,
            PullPermitExecutionStatus::Succeeded
        );
        assert_eq!(state.results[0].stage, "completed");
    }

    #[tokio::test]
    async fn worker_rollback_preflight_failure_never_switches_generation() {
        let authority = NodeKeypair::from_secret_bytes([89; 32]);
        let publisher = NodeKeypair::from_secret_bytes([90; 32]);
        let previous = format!("/nix/store/{}", "0".repeat(32) + "-previous");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Err(NodError::store_path(
            "store.closure.mismatch",
            "previous closure digest changed",
        )));
        let mut permit = permit_by(
            &authority,
            "p-rollback-fail",
            GitOpsPullAction::Rollback,
            &previous,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        permit.expected_closure_digest = "a".repeat(64);
        permit.sign(&authority).unwrap();
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Rollback],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let caps = executor.capabilities();
        assert_eq!(
            caps,
            vec![
                builtin::EXEC_STATUS.to_string(),
                builtin::STORE_PULL.to_string()
            ]
        );
        assert!(!caps
            .iter()
            .any(|cap| cap == builtin::EXEC_ROLLBACK || cap == builtin::EXEC_HEALTH));
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "pull");
        assert!(state.results[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("gitops.pull_closure_unavailable"));
    }

    #[tokio::test]
    async fn worker_rollback_preflight_without_sources_verifies_local_closure() {
        let authority = NodeKeypair::from_secret_bytes([93; 32]);
        let previous = format!("/nix/store/{}", "0".repeat(32) + "-previous");
        let executor = Arc::new(FakeExecutor::new());
        let mut permit = permit_by(
            &authority,
            "p-rollback-local",
            GitOpsPullAction::Rollback,
            &previous,
            Vec::new(),
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        permit.expected_closure_digest = "a".repeat(64);
        permit.sign(&authority).unwrap();
        let (worker, store, _, _) = queued_worker(
            target_config(&[]),
            vec![permit],
            vec![GitOpsPullAction::Rollback],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert_eq!(
            executor.capabilities(),
            vec![builtin::EXEC_STATUS.to_string()]
        );
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "pull");
        assert!(state.results[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("gitops.pull_closure_unavailable"));
    }

    #[tokio::test]
    async fn worker_skips_duplicate_activation_when_closure_is_already_active() {
        let authority = NodeKeypair::from_secret_bytes([81; 32]);
        let publisher = NodeKeypair::from_secret_bytes([82; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-active");
        let executor = Arc::new(FakeExecutor::new());
        *executor.current_closure.lock().unwrap() = Some(expected.clone());
        executor.push_pull(Ok(pull_report(&expected)));
        let permit = permit_by(
            &authority,
            "p-active",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(!executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_ACTIVATE));
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(
            state.results[0].status,
            PullPermitExecutionStatus::Succeeded
        );
    }

    #[tokio::test]
    async fn worker_expired_degraded_and_disallowed_permits_record_failed_results() {
        let authority = NodeKeypair::from_secret_bytes([83; 32]);
        let publisher = NodeKeypair::from_secret_bytes([84; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-fail");
        let now_secs = now().timestamp() as u64;
        let expired = permit_by(
            &authority,
            "p-expired",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now_secs - 100,
            now_secs - 1,
        );
        let executor = Arc::new(FakeExecutor::new());
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![expired],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(
            executor.calls().is_empty(),
            "expired permit has no side effects"
        );
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "authorization");

        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        *executor.health.lock().unwrap() = HealthVerdict::Degraded {
            problems: vec!["bad.service".into()],
        };
        let degraded = permit_by(
            &authority,
            "p-degraded",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now_secs - 5,
            now_secs + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![degraded],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "health");

        let executor = Arc::new(FakeExecutor::new());
        let disallowed = permit_by(
            &authority,
            "p-action",
            GitOpsPullAction::Rollback,
            "",
            Vec::new(),
            1,
            now_secs - 5,
            now_secs + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[]),
            vec![disallowed],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(executor.calls().is_empty());
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "policy");
    }

    #[tokio::test]
    async fn worker_status_snapshot_exposes_pending_and_latest_result() {
        let authority = NodeKeypair::from_secret_bytes([85; 32]);
        let publisher = NodeKeypair::from_secret_bytes([86; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-status");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        let permit = permit_by(
            &authority,
            "p-status",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, _, _, _) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor,
        )
        .await;
        let before = worker.status().await;
        assert_eq!(before.pending.len(), 1);
        assert!(before.latest_result.is_none());
        worker.process_pending().await.unwrap();
        let after = worker.status().await;
        assert!(after.pending.is_empty());
        assert_eq!(after.executed_count, 1);
        assert_eq!(after.latest_result.as_ref().unwrap().permit_id, "p-status");
    }
    #[tokio::test]
    async fn worker_rejects_mismatched_closure_digest_and_records_failure_events_audit() {
        let authority = NodeKeypair::from_secret_bytes([94; 32]);
        let publisher = NodeKeypair::from_secret_bytes([95; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-digest");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(json!({
            "root": expected,
            "closure_digest": "b".repeat(64),
        })));
        let permit = permit_by(
            &authority,
            "p-digest-mismatch",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, events, audit) = queued_worker(
            target_config(&[publisher.node_id()]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(!executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_ACTIVATE));
        let state = store.load().await.unwrap().unwrap();
        assert_eq!(state.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(state.results[0].stage, "pull");
        assert!(state.results[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("closure digest"));
        assert!(events.events.lock().unwrap().iter().any(|event| matches!(
            event,
            Event::GitOpsPermitExecuted {
                permit_id,
                ok: false,
                ..
            } if permit_id == "p-digest-mismatch"
        )));
        let entries = audit.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].operation, AuditOperation::deploy());
        assert_eq!(entries[0].outcome, "failed");
    }

    fn rollback_config(
        trusted: &[NodeId],
        local_rollback: bool,
        actions: Vec<GitOpsPullAction>,
    ) -> NodeConfig {
        let mut config = target_config(trusted);
        let gitops = config.gitops.as_mut().expect("gitops config");
        gitops.pull.local_rollback = Some(local_rollback);
        gitops.pull.actions = actions;
        config
    }

    async fn resume_worker(
        stage: LocalRollbackStage,
        health: Option<HealthVerdict>,
        previous_closure: Option<&str>,
        outcome: Option<LocalRollbackOutcome>,
        current_closure: Option<&str>,
    ) -> (
        Arc<FakeExecutor>,
        LocalRollbackState,
        PullPermitExecutionRecord,
        Arc<RecordingEvents>,
        Arc<RecordingAudit>,
    ) {
        let authority = NodeKeypair::from_secret_bytes([96; 32]);
        let publisher = NodeKeypair::from_secret_bytes([97; 32]);
        let expected = format!("/nix/store/{}", "2".repeat(32) + "-resume-target");
        let expected_for_state = expected.clone();
        let executor = Arc::new(FakeExecutor::new());
        *executor.current_closure.lock().unwrap() = current_closure.map(str::to_string);
        let permit = permit_by(
            &authority,
            "p-resume",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let rollback_store = Arc::new(MemoryLocalRollbackStore::default());
        let mut seeded = LocalRollbackState::new();
        seeded.in_flight = Some(LocalRollbackInFlight {
            permit_id: "p-resume".into(),
            target_host: "target-a".into(),
            action: GitOpsPullAction::Switch,
            target_closure: expected_for_state.clone(),
            previous_closure: previous_closure.map(str::to_string),
            stage,
            health,
            started_at: now(),
        });
        if let Some(outcome) = outcome {
            seeded.push_outcome(outcome);
        }
        rollback_store.seed(seeded.clone()).await;
        let (worker, store, events, audit) = queued_worker_with_rollback(
            rollback_config(&[publisher.node_id()], true, vec![GitOpsPullAction::Switch]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
            rollback_store,
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let record = store
            .load()
            .await
            .unwrap()
            .unwrap()
            .results
            .last()
            .cloned()
            .expect("record");
        (executor, seeded, record, events, audit)
    }

    #[tokio::test]
    async fn worker_local_rollback_restores_previous_closure_quarantines_and_records_evidence() {
        let authority = NodeKeypair::from_secret_bytes([98; 32]);
        let publisher = NodeKeypair::from_secret_bytes([99; 32]);
        let expected = format!("/nix/store/{}", "3".repeat(32) + "-broken");
        let previous = "/nix/store/old".to_string();
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        let degraded = HealthVerdict::Degraded {
            problems: vec!["unit podman-web.service: inactive (failed)".into()],
        };
        executor.push_activate_health(degraded.clone());
        executor.push_activate_health(HealthVerdict::Healthy);
        let permit = permit_by(
            &authority,
            "p-rb",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let rollback_store = Arc::new(MemoryLocalRollbackStore::default());
        let (worker, store, events, audit) = queued_worker_with_rollback(
            rollback_config(&[publisher.node_id()], true, vec![GitOpsPullAction::Switch]),
            vec![permit.clone()],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
            rollback_store.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);

        let activations: Vec<_> = executor
            .calls()
            .into_iter()
            .filter(|request| request.capability.as_str() == builtin::EXEC_ACTIVATE)
            .collect();
        assert_eq!(activations.len(), 2, "one target + one rollback activation");
        assert_eq!(activations[0].arguments["closure"], expected);
        assert_eq!(activations[0].operation_id, "gitops-permit:p-rb:activate");
        assert_eq!(activations[1].arguments["closure"], previous);
        assert_eq!(activations[1].arguments["action"], "switch");
        assert_eq!(
            activations[1].operation_id,
            "gitops-permit:p-rb:local-rollback"
        );
        assert_eq!(
            activations[1].idempotency_key,
            "gitops-permit:p-rb:local-rollback:request"
        );
        assert_eq!(
            activations[1].plan_hash.as_deref(),
            Some(permit.plan_hash.as_str())
        );
        assert_eq!(
            activations[1].actor_chain.last().unwrap().display_id(),
            format!("node:{}", authority.node_id())
        );

        let result = &store.load().await.unwrap().unwrap().results[0];
        assert_eq!(result.status, PullPermitExecutionStatus::Failed);
        assert_eq!(result.stage, "health");
        assert_eq!(result.health, Some(degraded));
        let rollback = result.local_rollback.as_ref().expect("rollback outcome");
        assert_eq!(rollback.status, LocalRollbackStatus::Succeeded);
        assert_eq!(
            rollback.previous_closure.as_deref(),
            Some(previous.as_str())
        );
        assert_eq!(rollback.reason_code, None);

        let state = rollback_store.snapshot().await.expect("rollback state");
        assert!(state.is_quarantined(&expected));
        assert_eq!(state.outcomes.len(), 1);
        let in_flight = state.in_flight.expect("done in-flight record");
        assert_eq!(in_flight.stage, LocalRollbackStage::Done);
        assert_eq!(
            in_flight.previous_closure.as_deref(),
            Some(previous.as_str())
        );

        {
            let recorded = events.events.lock().unwrap();
            assert!(recorded.iter().any(|event| matches!(
                event,
                Event::GitOpsPermitExecuted { verdict: Some(v), ok: false, .. } if v == "degraded"
            )));
            assert!(recorded.iter().any(|event| matches!(
                event,
                Event::PullLocalRollback { permit_id, outcome, reason_code: None, .. }
                    if permit_id == "p-rb" && outcome == "succeeded"
            )));
        }
        let entries = audit.entries.lock().unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.operation == AuditOperation::rollback()
                && entry.outcome == "succeeded"
                && entry
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("permit=p-rb"))));
    }

    #[tokio::test]
    async fn worker_refuses_quarantined_closure_without_activation() {
        let authority = NodeKeypair::from_secret_bytes([100; 32]);
        let publisher = NodeKeypair::from_secret_bytes([101; 32]);
        let expected = format!("/nix/store/{}", "4".repeat(32) + "-quarantined");
        let executor = Arc::new(FakeExecutor::new());
        let permit = permit_by(
            &authority,
            "p-q",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let rollback_store = Arc::new(MemoryLocalRollbackStore::default());
        let mut state = LocalRollbackState::new();
        state.quarantine_closure(&expected);
        rollback_store.seed(state).await;
        let (worker, store, _, _) = queued_worker_with_rollback(
            rollback_config(&[publisher.node_id()], true, vec![GitOpsPullAction::Switch]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
            rollback_store,
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(
            executor.calls().is_empty(),
            "quarantined closure must not pull or activate: {:?}",
            executor.capabilities()
        );
        let result = &store.load().await.unwrap().unwrap().results[0];
        assert_eq!(result.status, PullPermitExecutionStatus::Failed);
        assert_eq!(result.stage, "activation");
        assert!(result
            .detail
            .as_deref()
            .unwrap_or("")
            .contains(PULL_CLOSURE_QUARANTINED_CODE));
    }

    #[tokio::test]
    async fn worker_skips_local_rollback_without_previous_closure() {
        let authority = NodeKeypair::from_secret_bytes([102; 32]);
        let publisher = NodeKeypair::from_secret_bytes([103; 32]);
        let expected = format!("/nix/store/{}", "5".repeat(32) + "-first-boot");
        let executor = Arc::new(FakeExecutor::new());
        *executor.current_closure.lock().unwrap() = None;
        executor.push_pull(Ok(pull_report(&expected)));
        executor.push_activate_health(HealthVerdict::Degraded {
            problems: vec!["podman-web.service".into()],
        });
        let permit = permit_by(
            &authority,
            "p-first",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let rollback_store = Arc::new(MemoryLocalRollbackStore::default());
        let (worker, store, events, _) = queued_worker_with_rollback(
            rollback_config(&[publisher.node_id()], true, vec![GitOpsPullAction::Switch]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
            rollback_store.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert_eq!(
            executor
                .capabilities()
                .iter()
                .filter(|cap| *cap == builtin::EXEC_ACTIVATE)
                .count(),
            1,
            "no previous closure means no rollback activation"
        );
        let result = &store.load().await.unwrap().unwrap().results[0];
        let rollback = result.local_rollback.as_ref().expect("skipped outcome");
        assert_eq!(rollback.status, LocalRollbackStatus::Skipped);
        assert_eq!(
            rollback.reason_code.as_deref(),
            Some(REASON_NO_PREVIOUS_CLOSURE)
        );
        assert!(rollback.previous_closure.is_none());
        assert!(events.events.lock().unwrap().iter().any(|event| matches!(
            event,
            Event::PullLocalRollback { outcome, reason_code: Some(reason), .. }
                if outcome == "skipped" && reason == REASON_NO_PREVIOUS_CLOSURE
        )));
        assert!(rollback_store
            .snapshot()
            .await
            .unwrap()
            .is_quarantined(&expected));
    }

    #[tokio::test]
    async fn worker_records_rollback_unhealthy_without_looping() {
        let authority = NodeKeypair::from_secret_bytes([104; 32]);
        let publisher = NodeKeypair::from_secret_bytes([105; 32]);
        let expected = format!("/nix/store/{}", "6".repeat(32) + "-still-broken");
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        let degraded = HealthVerdict::Degraded {
            problems: vec!["podman-web.service".into()],
        };
        executor.push_activate_health(degraded.clone());
        executor.push_activate_health(degraded);
        let permit = permit_by(
            &authority,
            "p-unhealthy",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            rollback_config(&[publisher.node_id()], true, vec![GitOpsPullAction::Switch]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert_eq!(
            executor
                .capabilities()
                .iter()
                .filter(|cap| *cap == builtin::EXEC_ACTIVATE)
                .count(),
            2,
            "rollback must be attempted once"
        );
        let result = &store.load().await.unwrap().unwrap().results[0];
        let rollback = result.local_rollback.as_ref().expect("outcome");
        assert_eq!(rollback.status, LocalRollbackStatus::RollbackUnhealthy);
        assert_eq!(
            rollback.reason_code.as_deref(),
            Some(REASON_ROLLBACK_UNHEALTHY)
        );
    }

    #[tokio::test]
    async fn worker_never_rolls_back_for_non_degraded_or_non_switch_test() {
        let authority = NodeKeypair::from_secret_bytes([106; 32]);
        let publisher = NodeKeypair::from_secret_bytes([107; 32]);
        let expected = format!("/nix/store/{}", "7".repeat(32) + "-no-rollback");
        let cases = [
            (
                HealthVerdict::DegradedPreExisting {
                    problems: vec!["x".into()],
                },
                GitOpsPullAction::Switch,
                true,
                None,
            ),
            (
                HealthVerdict::Unverified {
                    reason: "probe".into(),
                },
                GitOpsPullAction::Switch,
                true,
                None,
            ),
            (
                HealthVerdict::PendingReboot,
                GitOpsPullAction::Switch,
                true,
                None,
            ),
            (
                HealthVerdict::Degraded {
                    problems: vec!["x".into()],
                },
                GitOpsPullAction::Switch,
                false,
                None,
            ),
            (
                HealthVerdict::Degraded {
                    problems: vec!["x".into()],
                },
                GitOpsPullAction::Boot,
                true,
                None,
            ),
        ];
        for (index, (verdict, action, rollback_enabled, activate_error)) in
            cases.into_iter().enumerate()
        {
            let executor = Arc::new(FakeExecutor::new());
            executor.push_pull(Ok(pull_report(&expected)));
            executor.push_activate_health(verdict.clone());
            if let Some(error) = activate_error {
                *executor.activate_error.lock().unwrap() = Some(error);
            }
            let permit = permit_by(
                &authority,
                &format!("p-case-{index}"),
                action,
                &expected,
                vec![source(&publisher, "nod-iroh:v1:publisher")],
                1,
                now().timestamp() as u64 - 5,
                now().timestamp() as u64 + 300,
            );
            let (worker, store, _, _) = queued_worker(
                rollback_config(
                    &[publisher.node_id()],
                    rollback_enabled,
                    vec![GitOpsPullAction::Switch, GitOpsPullAction::Boot],
                ),
                vec![permit],
                vec![GitOpsPullAction::Switch, GitOpsPullAction::Boot],
                executor.clone(),
            )
            .await;
            assert_eq!(worker.process_pending().await.unwrap(), 1);
            let activations = executor
                .capabilities()
                .iter()
                .filter(|cap| *cap == builtin::EXEC_ACTIVATE)
                .count();
            assert!(activations <= 1, "case {index} must not roll back");
            let result = &store.load().await.unwrap().unwrap().results[0];
            assert!(
                result.local_rollback.is_none(),
                "case {index} must not record a rollback outcome"
            );
        }

        // Activation command failure (pre-health) never triggers rollback either.
        let executor = Arc::new(FakeExecutor::new());
        executor.push_pull(Ok(pull_report(&expected)));
        *executor.activate_error.lock().unwrap() = Some(NodError::local_activate("switch failed"));
        let permit = permit_by(
            &authority,
            "p-activate-error",
            GitOpsPullAction::Switch,
            &expected,
            vec![source(&publisher, "nod-iroh:v1:publisher")],
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            rollback_config(&[publisher.node_id()], true, vec![GitOpsPullAction::Switch]),
            vec![permit],
            vec![GitOpsPullAction::Switch],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        let result = &store.load().await.unwrap().unwrap().results[0];
        assert_eq!(result.stage, "activation");
        assert!(result.local_rollback.is_none());
    }

    #[tokio::test]
    async fn worker_rollback_permit_for_running_closure_is_a_noop() {
        let authority = NodeKeypair::from_secret_bytes([108; 32]);
        let expected = format!("/nix/store/{}", "8".repeat(32) + "-already-running");
        let executor = Arc::new(FakeExecutor::new());
        *executor.current_closure.lock().unwrap() = Some(expected.clone());
        let permit = permit_by(
            &authority,
            "p-noop",
            GitOpsPullAction::Rollback,
            &expected,
            Vec::new(),
            1,
            now().timestamp() as u64 - 5,
            now().timestamp() as u64 + 300,
        );
        let (worker, store, _, _) = queued_worker(
            target_config(&[]),
            vec![permit],
            vec![GitOpsPullAction::Rollback],
            executor.clone(),
        )
        .await;
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert_eq!(
            executor.capabilities(),
            vec![builtin::EXEC_STATUS.to_string()],
            "rollback for an already-running closure must not activate"
        );
        let result = &store.load().await.unwrap().unwrap().results[0];
        assert_eq!(result.status, PullPermitExecutionStatus::Succeeded);
        assert_eq!(result.stage, "completed");
    }

    #[tokio::test]
    async fn worker_resumes_crash_at_each_inflight_stage() {
        let expected = format!("/nix/store/{}", "2".repeat(32) + "-resume-target");
        let previous = "/nix/store/old";

        // activating + already active: observe health, do not re-activate.
        let (executor, _, record, _, _) = resume_worker(
            LocalRollbackStage::Activating,
            None,
            Some(previous),
            None,
            Some(&expected),
        )
        .await;
        assert_eq!(record.status, PullPermitExecutionStatus::Succeeded);
        assert!(!executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_ACTIVATE));
        assert!(executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_HEALTH));

        // observing with a stored Degraded verdict: roll back without activating target.
        let (executor, _, record, _, _) = resume_worker(
            LocalRollbackStage::Observing,
            Some(HealthVerdict::Degraded {
                problems: vec!["podman-web.service".into()],
            }),
            Some(previous),
            None,
            Some(&expected),
        )
        .await;
        let activations: Vec<_> = executor
            .calls()
            .into_iter()
            .filter(|request| request.capability.as_str() == builtin::EXEC_ACTIVATE)
            .collect();
        assert_eq!(activations.len(), 1);
        assert_eq!(activations[0].arguments["closure"], previous);
        assert_eq!(
            activations[0].operation_id,
            "gitops-permit:p-resume:local-rollback"
        );
        assert_eq!(
            record.local_rollback.as_ref().unwrap().status,
            LocalRollbackStatus::Succeeded
        );

        // rolling_back: completes the rollback activation once.
        let (executor, _, record, _, _) = resume_worker(
            LocalRollbackStage::RollingBack,
            Some(HealthVerdict::Degraded {
                problems: vec!["podman-web.service".into()],
            }),
            Some(previous),
            None,
            Some(&expected),
        )
        .await;
        let activations: Vec<_> = executor
            .calls()
            .into_iter()
            .filter(|request| request.capability.as_str() == builtin::EXEC_ACTIVATE)
            .collect();
        assert_eq!(activations.len(), 1);
        assert_eq!(activations[0].arguments["closure"], previous);
        assert_eq!(
            record.local_rollback.as_ref().unwrap().status,
            LocalRollbackStatus::Succeeded
        );

        // done: report the recorded outcome without any activation or rollback.
        let stored = LocalRollbackOutcome {
            permit_id: "p-resume".into(),
            status: LocalRollbackStatus::RollbackUnhealthy,
            previous_closure: Some(previous.into()),
            reason_code: Some(REASON_ROLLBACK_UNHEALTHY.into()),
            detail: Some("restored closure is still degraded".into()),
            finished_at: now(),
        };
        let (executor, _, record, _, _) = resume_worker(
            LocalRollbackStage::Done,
            Some(HealthVerdict::Degraded {
                problems: vec!["podman-web.service".into()],
            }),
            Some(previous),
            Some(stored.clone()),
            Some(&expected),
        )
        .await;
        assert!(!executor
            .capabilities()
            .iter()
            .any(|cap| cap == builtin::EXEC_ACTIVATE));
        assert_eq!(record.local_rollback, Some(stored));
        assert_eq!(record.stage, "health");
    }
}
