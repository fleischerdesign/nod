//! Local capability provider: executes node capabilities locally behind the
//! domain `CapabilityExecutorPort`, used by the daemon's local UDS API, the
//! node protocol server and embedded CLI fallback.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::identity_store::FileOperationJournalStore;
use crate::source::{import_source, sync_source};
use nod_application::context::AppContext;
use nod_application::contract::{ApiError, ErrorKind};
use nod_application::governance::{
    enforce_destructive, policy_capability_for_node, DestructiveCheck,
};
use nod_application::observability::OperationEvents;
use nod_application::operations::integration::{
    integration_apply, integration_check, integration_plan, integration_rollback,
    integration_status_with, IntegrationApplyInput, IntegrationCheckInput, IntegrationPlanInput,
    IntegrationRollbackInput, IntegrationStatusRequest,
};
use nod_application::operations::store::{
    cache_serve, store_pull_with_progress, store_serve, CacheServeInput, StorePullInput,
    StoreServeInput,
};
use nod_application::operations::OperationsContext;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::capability::{builtin, NodeDescriptor};
use nod_domain::closure::ClosureRequest;
use nod_domain::errors::NodError;
use nod_domain::event::EventCursor;
use nod_domain::governance::PolicySet;
use nod_domain::health::HealthContract;
use nod_domain::host::HostEntity;
use nod_domain::idempotency::{JournalOutcome, JournalState};
use nod_domain::node_config::NodeConfig;
use nod_domain::permit::PullPermitStatus;
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
    NodeEventQueryPort,
};
use nod_domain::ports::identity::OperationJournalPort;
use nod_domain::time::now;

/// Local node capability executor.
pub struct LocalCapabilityHandler {
    ctx: Arc<AppContext>,
    flake_path: PathBuf,
    state_dir: PathBuf,
    node_config: NodeConfig,
    descriptor: NodeDescriptor,
    enforce_capabilities: bool,
    enforce_policy: bool,
    policy_slot: Option<Arc<std::sync::RwLock<Option<Arc<PolicySet>>>>>,
    journal_enabled: bool,
    event_source: Option<Arc<dyn NodeEventQueryPort>>,
    journal: FileOperationJournalStore,
    journal_lock: Mutex<()>,
}

impl LocalCapabilityHandler {
    /// Builds a handler for one node.
    pub fn new(
        ctx: Arc<AppContext>,
        flake_path: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        node_config: NodeConfig,
        descriptor: NodeDescriptor,
    ) -> Self {
        let state_dir = state_dir.into();
        let journal = FileOperationJournalStore::for_state(&state_dir);
        Self {
            ctx,
            flake_path: flake_path.into(),
            state_dir,
            node_config,
            descriptor,
            enforce_capabilities: true,
            enforce_policy: false,
            policy_slot: None,
            journal_enabled: true,
            event_source: None,
            journal,
            journal_lock: Mutex::new(()),
        }
    }

    /// Enables or disables the persisted operation idempotency journal.
    /// Embedded single-shot CLI contexts run without a daemon state lock and
    /// may not be able to write the system state directory.
    pub fn with_journal(mut self, enabled: bool) -> Self {
        self.journal_enabled = enabled;
        self
    }

    /// Clears orphaned in-progress journal records left by a previous daemon
    /// process after restart.
    ///
    /// The daemon runtime lock guarantees no operation from the previous
    /// process still executes inside this process, and side effects with a
    /// durable activation record are reconciled idempotently by their own
    /// record/lock. Removing the stale `InProgress` entry lets a replayed
    /// idempotency key run again instead of failing forever with a conflict.
    pub async fn recover_interrupted_operations(&self) -> Result<usize, NodError> {
        if !self.journal_enabled {
            return Ok(0);
        }
        let _guard = self.journal_lock.lock().await;
        let mut journal = self.journal.load()?;
        let cleared = journal.clear_in_progress();
        if cleared > 0 {
            self.journal.save(&journal)?;
        }
        Ok(cleared)
    }

    /// Enables or disables effective-capability enforcement (daemon nodes
    /// enforce; embedded single-shot CLI contexts may opt out).
    pub fn with_enforce_capabilities(mut self, enforce: bool) -> Self {
        self.enforce_capabilities = enforce;
        self
    }

    /// Enables local policy enforcement for capability execution.
    pub fn with_enforce_policy(mut self, enforce: bool) -> Self {
        self.enforce_policy = enforce;
        self
    }

    /// Binds the live daemon policy slot so reloads take effect immediately.
    pub fn with_policy_slot(
        mut self,
        slot: Arc<std::sync::RwLock<Option<Arc<PolicySet>>>>,
    ) -> Self {
        self.policy_slot = Some(slot);
        self
    }

    /// Binds the local event journal query source used by `exec.events`.
    pub fn with_event_source(mut self, source: Arc<dyn NodeEventQueryPort>) -> Self {
        self.event_source = Some(source);
        self
    }

    fn current_policy(&self) -> Option<Arc<PolicySet>> {
        self.policy_slot
            .as_ref()
            .and_then(|slot| slot.read().ok().and_then(|guard| guard.clone()))
            .or_else(|| self.ctx.policy())
    }

    fn operations_context(&self) -> OperationsContext {
        OperationsContext::new(self.ctx.clone(), &self.flake_path)
            .with_policy(self.current_policy())
            .with_state_dir(self.state_dir.clone())
            .with_integration_state_dir(self.state_dir.clone())
    }

    fn operations_context_for(&self, request: &CapabilityRequest) -> OperationsContext {
        let principal = request.actor_chain.last().cloned();
        self.operations_context()
            .with_principal(principal)
            .with_approval_assertion(request.approval_assertion.clone())
    }

    fn authorize_request(
        &self,
        request: &CapabilityRequest,
        capability: &str,
    ) -> Result<(), NodError> {
        if !self.enforce_policy {
            return Ok(());
        }
        let ops = self.operations_context_for(request);
        let mapped = policy_capability_for_node(capability);
        let capabilities: Vec<&str> = if mapped == capability {
            vec![capability]
        } else {
            vec![capability, mapped]
        };
        let hosts = vec![nod_domain::governance::PolicyHost {
            name: request.target.clone(),
            tags: self.node_config.tags.clone(),
            roles: self.node_config.roles.clone(),
        }];
        let permit = ops
            .authorize_candidates(&capabilities, &hosts, now())
            .map_err(api_to_nod_error)?;
        if permit.constraints.plan_required && request.plan_hash.is_none() {
            return Err(NodError::policy(
                "plan.required",
                format!("policy requires a plan hash for '{capability}'"),
                false,
            ));
        }
        if let Some(assertion) = &request.approval_assertion {
            let assertion_capability = assertion.capability.as_str();
            let matches_capability = assertion_capability == capability
                || assertion_capability == mapped
                || policy_capability_for_node(assertion_capability) == mapped;
            if !matches_capability {
                return Err(NodError::policy_with_reason(
                    "policy.approval_invalid",
                    format!(
                        "approval capability '{}' does not match '{capability}'",
                        assertion.capability
                    ),
                    "capability_mismatch",
                ));
            }
            if let Some(plan_hash) = &request.plan_hash {
                if plan_hash != &assertion.plan_hash {
                    return Err(NodError::policy_with_reason(
                        "policy.approval_invalid",
                        "approval plan hash does not match the operation plan",
                        "plan_mismatch",
                    ));
                }
            }
        }
        if permit.requires_approval && request.approval_assertion.is_none() {
            let has_local_approval = request
                .arguments
                .get("approval_id")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty());
            if !has_local_approval {
                return Err(NodError::policy(
                    "policy.approval_required",
                    format!("capability '{capability}' requires an approval"),
                    false,
                ));
            }
        }
        Ok(())
    }

    fn check_advertised(&self, request: &CapabilityRequest) -> Result<(), NodError> {
        if !self.enforce_capabilities {
            return Ok(());
        }
        let Some(advertised) = self.descriptor.capability(&request.capability) else {
            return Err(NodError::capability(
                "capability.unavailable",
                format!(
                    "capability `{}` is not effective on this node",
                    request.capability
                ),
            ));
        };
        if let Some(version) = &request.capability_version {
            if version != &advertised.version {
                return Err(NodError::capability(
                    "capability.version_mismatch",
                    format!(
                        "capability `{}` requires version {version}, node advertises {}",
                        request.capability, advertised.version
                    ),
                ));
            }
        }
        Ok(())
    }

    async fn begin_journal(&self, request: &CapabilityRequest) -> Result<Option<Value>, NodError> {
        if !self.journal_enabled {
            return Ok(None);
        }
        let _guard = self.journal_lock.lock().await;
        let mut journal = self.journal.load()?;
        let now_ts = now();
        let outcome = journal
            .begin(
                &request.operation_id,
                &request.idempotency_key,
                request.peer,
                request.capability.as_str(),
                now_ts,
            )
            .map_err(|error| NodError::conflict(error.to_string()))?;
        match outcome {
            JournalOutcome::Accepted(_) => {
                self.journal.save(&journal)?;
                Ok(None)
            }
            JournalOutcome::InProgress(_) => Err(NodError::conflict(format!(
                "operation `{}` is already in progress",
                request.operation_id
            ))),
            JournalOutcome::Duplicate(record) => match record.state {
                JournalState::Completed => record
                    .result
                    .ok_or_else(|| NodError::internal("completed journal record has no result"))
                    .map(Some),
                // Only a failed store.pull capability record is retryable
                // under the same key (ADR-086): reopen it and let normal
                // execute_inner re-authorize/re-verify and run the pull.
                // Failed records for every other capability stay fail-closed.
                JournalState::Failed
                    if record.capability.as_str() == builtin::STORE_PULL
                        && request.capability.as_str() == builtin::STORE_PULL =>
                {
                    journal
                        .restart_failed(&request.operation_id, now_ts)
                        .map_err(|error| NodError::conflict(error.to_string()))?;
                    self.journal.save(&journal)?;
                    Ok(None)
                }
                JournalState::Failed => {
                    let message = record
                        .error
                        .as_ref()
                        .and_then(|value| value.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("previous operation failed");
                    Err(NodError::capability(
                        "capability.idempotency_replay_failed",
                        message.to_string(),
                    ))
                }
                JournalState::Cancelled => Err(NodError::conflict(format!(
                    "operation `{}` was cancelled",
                    request.operation_id
                ))),
                JournalState::InProgress => Err(NodError::conflict(format!(
                    "operation `{}` is already in progress",
                    request.operation_id
                ))),
            },
        }
    }

    async fn finish_journal(&self, request: &CapabilityRequest, result: &Result<Value, NodError>) {
        if !self.journal_enabled {
            return;
        }
        let _guard = self.journal_lock.lock().await;
        let Ok(mut journal) = self.journal.load() else {
            return;
        };
        let now_ts = now();
        match result {
            Ok(value) => {
                let _ = journal.complete(&request.operation_id, value.clone(), now_ts);
            }
            Err(error) => {
                let payload = json!({
                    "code": error_code(error),
                    "message": error.to_string(),
                });
                let _ = journal.fail(&request.operation_id, payload, now_ts);
            }
        }
        let _ = self.journal.save(&journal);
    }

    async fn execute_inner(
        &self,
        request: &CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<Value, NodError> {
        if let Some(deadline) = request.deadline {
            if now() > deadline {
                return Err(NodError::timeout(format!(
                    "operation `{}` deadline elapsed",
                    request.operation_id
                )));
            }
        }
        let args = &request.arguments;
        match request.capability.as_str() {
            builtin::EXEC_EVAL => self.exec_eval(args, progress, request).await,
            builtin::EXEC_BUILD => self.exec_build(args, progress, request).await,
            builtin::EXEC_ACTIVATE => self.exec_activate(args, progress, request).await,
            builtin::EXEC_ROLLBACK => self.exec_rollback(args, request).await,
            builtin::EXEC_HEALTH => self.exec_health(args, request).await,
            builtin::EXEC_PROBE => {
                self.authorize_request(request, builtin::EXEC_PROBE)?;
                Ok(json!({ "reachable": true }))
            }
            builtin::EXEC_STATUS => self.exec_status(args, request).await,
            builtin::EXEC_GENERATIONS => self.exec_generations(args, request).await,
            builtin::EXEC_STORE => self.exec_store(args, progress, request).await,
            builtin::EXEC_EVENTS => self.exec_events(args, request).await,
            builtin::EXEC_COMMAND => {
                self.exec_command(&request.target, args, progress, request)
                    .await
            }
            builtin::GIT_SYNC => {
                self.authorize_request(request, builtin::GIT_SYNC)?;
                sync_source(args).await
            }
            builtin::SOURCE_IMPORT => {
                self.authorize_request(request, builtin::SOURCE_IMPORT)?;
                import_source(args).await
            }
            builtin::PROVIDER_RUN => self.provider_run(args, progress, request).await,
            builtin::STORE_PULL => {
                self.authorize_request(request, builtin::STORE_PULL)?;
                let input: StorePullInput = parse_args(args)?;
                let ops = self.operations_context_for(request);
                let output = store_pull_with_progress(&ops, input, progress)
                    .await
                    .map_err(api_to_nod_error)?;
                serde_json::to_value(output).map_err(|error| NodError::internal(error.to_string()))
            }
            builtin::STORE_SERVE => {
                self.authorize_request(request, builtin::STORE_SERVE)?;
                let input: StoreServeInput = parse_args(args)?;
                let ops = self.operations_context_for(request);
                let output = store_serve(&ops, input).await.map_err(api_to_nod_error)?;
                serde_json::to_value(output).map_err(|error| NodError::internal(error.to_string()))
            }
            builtin::CACHE_SERVE => {
                let input: CacheServeInput = parse_args(args)?;
                let ops = self.operations_context_for(request);
                let output = cache_serve(&ops, input).await.map_err(api_to_nod_error)?;
                serde_json::to_value(output).map_err(|error| NodError::internal(error.to_string()))
            }
            other => Err(NodError::capability(
                "capability.unavailable",
                format!("capability `{other}` is not implemented by this node"),
            )),
        }
    }

    async fn exec_eval(
        &self,
        args: &Value,
        progress: Option<CapabilityProgressCallback>,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_EVAL)?;
        if let Some(callback) = &progress {
            callback("eval", Some("evaluating expression"), None);
        }
        let flake_path = args
            .get("flake_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.flake_path.clone());
        let host_name = args
            .get("host_name")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("exec.eval requires `host_name`"))?;
        let expr = args
            .get("expr")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("exec.eval requires `expr`"))?;
        let json_output = args.get("json").and_then(Value::as_bool).unwrap_or(false);
        let raw_output = self
            .ctx
            .evaluator()
            .eval_expr(&flake_path, host_name, expr, json_output)
            .await?;
        let json_value = if json_output {
            serde_json::from_str::<Value>(&raw_output).ok()
        } else {
            None
        };
        Ok(json!({
            "host": host_name,
            "expression": expr,
            "output": raw_output,
            "json_value": json_value,
        }))
    }

    async fn exec_build(
        &self,
        args: &Value,
        progress: Option<CapabilityProgressCallback>,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_BUILD)?;
        if let Some(callback) = &progress {
            callback("build", Some("building toplevel closure"), None);
        }
        let flake_path = args
            .get("flake_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.flake_path.clone());
        let verbose = args
            .get("verbose")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(3600)
            .max(1);
        if let Some(raw_requests) = args.get("requests") {
            let requested_requests: Vec<ClosureRequest> =
                serde_json::from_value(raw_requests.clone()).map_err(|error| {
                    NodError::config(format!("invalid exec.build requests: {error}"))
                })?;
            // Builders evaluate requested closures from the supplied (pinned)
            // source path instead of trusting a caller-provided derivation
            // path; cache build-through requests carry no flake attribute and
            // keep their already-resolved derivation. The realized output is
            // checked against the declared output path in either case.
            let mut build_requests = requested_requests.clone();
            for request in &mut build_requests {
                if request.closure_attr.is_some() {
                    request.declared = None;
                }
            }
            let results = tokio::time::timeout(
                Duration::from_secs(timeout_secs),
                self.ctx
                    .evaluator()
                    .realize_closures(&flake_path, &build_requests, None, verbose),
            )
            .await
            .map_err(|_| {
                NodError::timeout(format!("exec.build batch exceeded {timeout_secs}s"))
            })??;
            let store_service = self.ctx.store_path_service_opt();
            let builder_node_id = self.descriptor.node_id.clone();
            let mut output = Vec::with_capacity(results.len());
            for result in results {
                let requested = requested_requests
                    .iter()
                    .find(|request| request.target == result.target);
                match result.result {
                    Ok(realized) => {
                        let closure = realized.path.display().to_string();
                        if let Some(expected) = requested.and_then(|request| {
                            request.declared.as_ref().map(|declared| &declared.out_path)
                        }) {
                            if realized.path != *expected {
                                output.push(json!({
                                    "target": result.target,
                                    "ok": false,
                                    "error": format!(
                                        "builder realized {} but the declared output path is {}",
                                        realized.path.display(),
                                        expected.display()
                                    ),
                                }));
                                continue;
                            }
                        }
                        let mut entry = json!({
                            "target": result.target,
                            "ok": true,
                            "closure": closure,
                            "builder_node_id": builder_node_id,
                        });
                        if let Some(service) = &store_service {
                            if let Some(callback) = &progress {
                                callback(
                                    "publish",
                                    Some(&format!("publishing closure for {}", result.target)),
                                    None,
                                );
                            }
                            let owner = format!("exec.build:{}", result.target);
                            let ttl = Some(service.options().cleanup.published_root_ttl_secs);
                            match service.publish_closure(&closure, &owner, ttl).await {
                                Ok(reference) => {
                                    entry["store_closure"] = serde_json::to_value(&reference)
                                        .map_err(|error| NodError::internal(error.to_string()))?;
                                    if let Some(ticket) = &reference.source_ticket {
                                        entry["source_ticket"] = Value::String(ticket.clone());
                                    }
                                }
                                Err(error) => {
                                    entry = json!({
                                        "target": result.target,
                                        "ok": false,
                                        "error": format!(
                                            "closure realized at {closure} but store closure publication failed: {error}"
                                        ),
                                    });
                                }
                            }
                        }
                        output.push(entry);
                    }
                    Err(error) => output.push(json!({
                        "target": result.target,
                        "ok": false,
                        "error": error.to_string(),
                    })),
                }
            }
            let payload = json!({
                "results": output,
                "builder_node_id": builder_node_id,
            });
            return Ok(payload);
        }
        let host_name = args
            .get("host_name")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("exec.build requires `host_name`"))?;
        let closure_attr = args
            .get("closure_attr")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let closure = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            self.ctx.evaluator().build_toplevel(
                &flake_path,
                host_name,
                closure_attr,
                None,
                verbose,
            ),
        )
        .await
        .map_err(|_| {
            NodError::timeout(format!(
                "exec.build for `{host_name}` exceeded {timeout_secs}s"
            ))
        })??;
        let closure_str = closure.display().to_string();
        let mut result = json!({
            "host": host_name,
            "closure": closure_str,
            "builder_node_id": self.descriptor.node_id.clone(),
        });
        if let Some(service) = self.ctx.store_path_service_opt() {
            if let Some(callback) = &progress {
                callback(
                    "publish",
                    Some("publishing build output for store.serve"),
                    None,
                );
            }
            let owner = format!("exec.build:{host_name}");
            let ttl = Some(service.options().cleanup.published_root_ttl_secs);
            let reference = service.publish_closure(&closure_str, &owner, ttl).await?;
            result["store_closure"] = serde_json::to_value(&reference)
                .map_err(|error| NodError::internal(error.to_string()))?;
            if let Some(ticket) = &reference.source_ticket {
                result["source_ticket"] = Value::String(ticket.clone());
            }
        }
        Ok(result)
    }

    fn local_host(&self, args: &Value, target: &str) -> Result<HostEntity, NodError> {
        self.local_host_with_closure(args, target, None)
    }

    /// Resolves the local host for a capability call. When only a name (or no
    /// host field) is given, the device-local health contract is loaded from
    /// the activation closure (`closure`) or the running system (ADR-098).
    /// A missing contract file keeps the existing default checks.
    fn local_host_with_closure(
        &self,
        args: &Value,
        target: &str,
        closure: Option<&Path>,
    ) -> Result<HostEntity, NodError> {
        if let Some(host_value) = args.get("host") {
            if let Ok(mut host) = serde_json::from_value::<HostEntity>(host_value.clone()) {
                host.is_self = true;
                host.peer_endpoint = "local".to_string();
                host.validate_roles()?;
                return Ok(host);
            }
            if let Some(name) = host_value.as_str() {
                let mut host = HostEntity::new(name, "local", true);
                host.roles = vec!["server".to_string()];
                self.apply_local_health_contract(&mut host, closure)?;
                return Ok(host);
            }
        }
        let mut host = HostEntity::new(target, "local", true);
        host.roles = vec!["server".to_string()];
        self.apply_local_health_contract(&mut host, closure)?;
        Ok(host)
    }

    fn apply_local_health_contract(
        &self,
        host: &mut HostEntity,
        closure: Option<&Path>,
    ) -> Result<(), NodError> {
        let root = closure
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/run/current-system"));
        let path = root.join("etc/nod/health.json");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot read health contract {}: {error}",
                    path.display()
                )))
            }
        };
        let contract: HealthContract = serde_json::from_slice(&bytes).map_err(|error| {
            NodError::config(format!(
                "invalid health contract {}: {error}",
                path.display()
            ))
        })?;
        contract.validate()?;
        host.nod_config.health_checks = contract.into_health_config();
        Ok(())
    }

    async fn exec_activate(
        &self,
        args: &Value,
        progress: Option<CapabilityProgressCallback>,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_ACTIVATE)?;
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("exec.activate requires `action`"))?;
        let verbose = args
            .get("verbose")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if action == "reboot" {
            let host = self.local_host(args, &self.node_config.state.root.display().to_string())?;
            let deployer = self.ctx.local_deployer();
            deployer.reboot(&host).await?;
            return Ok(json!({ "rebooted": true, "action": action }));
        }
        let closure = args
            .get("closure")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("exec.activate requires `closure`"))?;
        let host = self.local_host_with_closure(
            args,
            &self.node_config.state.root.display().to_string(),
            Some(Path::new(closure)),
        )?;
        let deployer = self.ctx.local_deployer();
        if let Some(callback) = &progress {
            callback(
                "activate",
                Some("activating closure under target lock"),
                None,
            );
        }
        let report = deployer
            .deploy_and_activate(&host, Path::new(closure), action, verbose)
            .await?;
        let findings = crate::health::probe::findings(&host, &report.health);
        if let Some(callback) = &progress {
            callback("health", Some("recording health verdict"), None);
        }
        Ok(json!({
            "host": host.name,
            "closure": closure,
            "action": action,
            "health": report.health,
            "findings": findings,
        }))
    }

    async fn exec_rollback(
        &self,
        args: &Value,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_ROLLBACK)?;
        let host = self.local_host(args, &self.node_config.state.root.display().to_string())?;
        self.ctx.local_deployer().rollback(&host).await?;
        Ok(json!({ "host": host.name, "rolled_back": true }))
    }

    async fn exec_health(
        &self,
        args: &Value,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_HEALTH)?;
        let host = self.local_host(args, &self.node_config.state.root.display().to_string())?;
        let health = self.ctx.local_deployer().observe_health(&host).await?;
        let findings = crate::health::probe::findings(&host, &health);
        Ok(json!({ "host": host.name, "health": health, "findings": findings }))
    }

    async fn exec_status(
        &self,
        args: &Value,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_STATUS)?;
        let host = self.local_host(args, &self.node_config.state.root.display().to_string())?;
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or("status");
        match kind {
            "current_closure" => {
                let closure = self.ctx.local_deployer().current_closure(&host).await?;
                Ok(json!({
                    "host": host.name,
                    "current_closure": closure.map(|path| path.display().to_string()),
                }))
            }
            "activation" => {
                let activation = self.ctx.local_deployer().activation_status().await?;
                Ok(json!({
                    "host": host.name,
                    "activation": activation,
                }))
            }
            "gitops_pull" => {
                let enabled = self
                    .node_config
                    .gitops
                    .as_ref()
                    .is_some_and(|gitops| gitops.pull.enabled);
                let local_rollback_enabled = self.node_config.local_rollback_effective();
                let mut status = if let Some(store) = self.ctx.pull_permit_state() {
                    match store.load().await? {
                        Some(state) => state.status(enabled),
                        None => PullPermitStatus {
                            enabled,
                            target_host: Some(host.name.clone()),
                            ..Default::default()
                        },
                    }
                } else {
                    PullPermitStatus {
                        enabled,
                        target_host: Some(host.name.clone()),
                        ..Default::default()
                    }
                };
                let rollback_state = match self.ctx.local_rollback_state() {
                    Some(store) => store.load().await?.unwrap_or_default(),
                    None => Default::default(),
                };
                status.local_rollback = rollback_state.status(local_rollback_enabled);
                status.boot_assessment =
                    nod_application::use_cases::boot_assessment::current_boot_assessment_status(
                        &self.ctx,
                    )
                    .await?;
                Ok(json!({
                    "host": host.name,
                    "pull": status,
                }))
            }
            "info" => {
                let closure = self.ctx.local_deployer().current_closure(&host).await?;
                let booted = std::fs::canonicalize("/run/booted-system").ok();
                let kernel_version = Command::new("uname")
                    .arg("-r")
                    .output()
                    .await
                    .ok()
                    .filter(|output| output.status.success())
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
                let uptime = Command::new("uptime")
                    .arg("-p")
                    .output()
                    .await
                    .ok()
                    .filter(|output| output.status.success())
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
                let health_status = Command::new("systemctl")
                    .arg("is-system-running")
                    .output()
                    .await
                    .ok()
                    .filter(|output| output.status.success())
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
                Ok(json!({
                    "host": host.name,
                    "current_closure": closure.map(|path| path.display().to_string()),
                    "booted_closure": booted.map(|path| path.display().to_string()),
                    "kernel_version": kernel_version,
                    "uptime": uptime,
                    "health_status": health_status,
                    "descriptor": self.descriptor,
                }))
            }
            _ => {
                let closure = self.ctx.local_deployer().current_closure(&host).await?;
                Ok(json!({
                    "host": host.name,
                    "current_closure": closure.map(|path| path.display().to_string()),
                    "descriptor": self.descriptor,
                }))
            }
        }
    }

    async fn exec_generations(
        &self,
        args: &Value,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_GENERATIONS)?;
        let host = self.local_host(args, &self.node_config.state.root.display().to_string())?;
        let store = self
            .ctx
            .local_store_opt()
            .ok_or_else(|| NodError::missing_binding("StorePort"))?;
        let generations = store.list_generations(&host).await?;
        Ok(json!({ "host": host.name, "generations": generations }))
    }

    async fn exec_store(
        &self,
        args: &Value,
        progress: Option<CapabilityProgressCallback>,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_STORE)?;
        let host = self.local_host(args, &self.node_config.state.root.display().to_string())?;
        let store = self
            .ctx
            .local_store_opt()
            .ok_or_else(|| NodError::missing_binding("StorePort"))?;
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("exec.store requires `action`"))?;
        if let Some(callback) = &progress {
            callback(action, Some("running local store operation"), None);
        }
        let value = match action {
            "collect_garbage" => {
                let options = args
                    .get("options")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| NodError::config(error.to_string()))?
                    .unwrap_or_default();
                serde_json::to_value(store.collect_garbage(&host, &options).await?)
                    .map_err(|error| NodError::internal(error.to_string()))?
            }
            "copy_closure" => {
                let closure = args.get("closure").and_then(Value::as_str).ok_or_else(|| {
                    NodError::config("exec.store copy_closure requires `closure`")
                })?;
                let options = args
                    .get("options")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| NodError::config(error.to_string()))?
                    .unwrap_or_default();
                serde_json::to_value(
                    store
                        .copy_closure(&host, Path::new(closure), &options)
                        .await?,
                )
                .map_err(|error| NodError::internal(error.to_string()))?
            }
            "optimize_store" => serde_json::to_value(store.optimize_store(&host).await?)
                .map_err(|error| NodError::internal(error.to_string()))?,
            "push_cache" => {
                let closure = args
                    .get("closure")
                    .and_then(Value::as_str)
                    .ok_or_else(|| NodError::config("exec.store push_cache requires `closure`"))?;
                let cache_uri = args
                    .get("cache_uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        NodError::config("exec.store push_cache requires `cache_uri`")
                    })?;
                serde_json::to_value(
                    store
                        .push_cache(&host, Path::new(closure), cache_uri)
                        .await?,
                )
                .map_err(|error| NodError::internal(error.to_string()))?
            }
            other => {
                return Err(NodError::config(format!(
                    "unknown exec.store action `{other}`"
                )))
            }
        };
        Ok(value)
    }

    async fn exec_events(
        &self,
        args: &Value,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        self.authorize_request(request, builtin::EXEC_EVENTS)?;
        let after = args
            .get("after")
            .and_then(Value::as_str)
            .map(EventCursor::parse)
            .transpose()
            .map_err(|error| NodError::config(error.to_string()))?;
        let tail = args.get("tail").and_then(Value::as_u64).map(|v| v as u32);
        let limit = args.get("limit").and_then(Value::as_u64).map(|v| v as u32);
        let Some(source) = &self.event_source else {
            return Ok(json!({
                "records": [],
                "next_cursor": null,
                "latest_cursor": null,
                "truncated": false,
            }));
        };
        let page = source.read_events(after, tail, limit)?;
        serde_json::to_value(page).map_err(|error| NodError::internal(error.to_string()))
    }

    async fn exec_command(
        &self,
        target: &str,
        args: &Value,
        progress: Option<CapabilityProgressCallback>,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        if !self.node_config.exec.command.enabled {
            return Err(NodError::capability(
                "capability.precondition",
                "exec.command is disabled in node configuration",
            ));
        }
        let argv: Vec<String> = args
            .get("argv")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| NodError::config(format!("exec.command argv: {error}")))?
            .unwrap_or_default();
        if argv.is_empty() || argv[0].trim().is_empty() {
            return Err(NodError::config("exec.command requires a non-empty argv"));
        }
        let now_ts = now();
        let ops = self.operations_context_for(request);
        let permit = ops
            .authorize(builtin::EXEC_COMMAND, &[], now_ts)
            .map_err(api_to_nod_error)?;
        let approval_id = args
            .get("approval_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        enforce_destructive(DestructiveCheck {
            capability: builtin::EXEC_COMMAND.to_string(),
            permit,
            approvers: ops.approvers(),
            computed_plan_hash: None,
            provided_plan_hash: None,
            approval_id,
            approval_assertion: ops.approval_assertion(),
            plan_supported: false,
            now: now_ts,
            approvals: ops.approvals(),
        })
        .await
        .map_err(|failure| failure.to_nod_error())?;
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .or(self.node_config.exec.command.timeout_secs)
            .unwrap_or(60)
            .max(1);
        if let Some(callback) = &progress {
            callback("command", Some("running argv-only command"), None);
        }
        let started = Instant::now();
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = args.get("cwd").and_then(Value::as_str) {
            command.current_dir(cwd);
        }
        let output = tokio::time::timeout(Duration::from_secs(timeout_secs), command.output())
            .await
            .map_err(|_| {
                NodError::timeout(format!("exec.command timed out after {timeout_secs}s"))
            })?
            .map_err(|error| {
                NodError::deployment(format!("cannot launch exec.command `{}`: {error}", argv[0]))
            })?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let exit_code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let success = output.status.success();
        let audit_host = if target.is_empty() { "local" } else { target };
        let audit = AuditEntry::new(
            audit_host,
            AuditOperation::command(),
            if success { "completed" } else { "failed" },
        )
        .with_duration_ms(duration_ms)
        .with_actor(Some(ops.actor()))
        .with_actor_chain(request.actor_chain.clone())
        .with_correlation_id(request.operation_id.clone())
        .with_executor(self.descriptor.node_id.clone())
        .with_capability(builtin::EXEC_COMMAND)
        .with_detail(format!(
            "exec.command argv={:?} exit_code={exit_code}",
            argv.first()
        ));
        if let Ok(store) = self.ctx.audit_store() {
            store.record(audit).await?;
        }
        Ok(json!({
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "success": success,
            "duration_ms": duration_ms,
        }))
    }

    async fn provider_run(
        &self,
        args: &Value,
        progress: Option<CapabilityProgressCallback>,
        request: &CapabilityRequest,
    ) -> Result<Value, NodError> {
        if let Some(callback) = &progress {
            callback("integration", Some("running integration capability"), None);
        }
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| NodError::config("provider.run requires `action`"))?;
        let mut ops = self.operations_context_for(request);
        if let Some(config) = args.get("config").and_then(Value::as_str) {
            ops = ops.with_integration_config(Some(PathBuf::from(config)));
        }
        let result = match action {
            "status" => {
                let request = IntegrationStatusRequest {
                    integration: args
                        .get("integration")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    state_dir: self.state_dir.clone(),
                    config: args
                        .get("config")
                        .and_then(Value::as_str)
                        .map(PathBuf::from),
                };
                let output = integration_status_with(&ops, request)
                    .await
                    .map_err(api_to_nod_error)?;
                serde_json::to_value(output)
                    .map_err(|error| NodError::internal(error.to_string()))?
            }
            "plan" => {
                let input: IntegrationPlanInput = parse_args(args)?;
                let output = integration_plan(&ops, input)
                    .await
                    .map_err(api_to_nod_error)?;
                serde_json::to_value(output)
                    .map_err(|error| NodError::internal(error.to_string()))?
            }
            "apply" => {
                let input: IntegrationApplyInput = parse_args(args)?;
                let output = integration_apply(&ops, input)
                    .await
                    .map_err(api_to_nod_error)?;
                serde_json::to_value(output)
                    .map_err(|error| NodError::internal(error.to_string()))?
            }
            "rollback" => {
                let input: IntegrationRollbackInput = parse_args(args)?;
                let output = integration_rollback(&ops, input)
                    .await
                    .map_err(api_to_nod_error)?;
                serde_json::to_value(output)
                    .map_err(|error| NodError::internal(error.to_string()))?
            }
            "check" => {
                let input: IntegrationCheckInput = parse_args(args)?;
                let output = integration_check(&ops, input)
                    .await
                    .map_err(api_to_nod_error)?;
                serde_json::to_value(output)
                    .map_err(|error| NodError::internal(error.to_string()))?
            }
            other => {
                return Err(NodError::config(format!(
                    "unknown provider.run action `{other}`"
                )))
            }
        };
        Ok(result)
    }
}

#[async_trait]
impl CapabilityExecutorPort for LocalCapabilityHandler {
    async fn execute_capability(
        &self,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        self.check_advertised(&request)?;
        if let Some(replayed) = self.begin_journal(&request).await? {
            return Ok(CapabilityResult {
                result: replayed,
                duration_ms: Some(0),
            });
        }
        let started = Instant::now();
        let events = self.ctx.event_sink().map(|_| {
            OperationEvents::start(
                &self.ctx,
                request.capability.as_str(),
                vec![request.target.clone()],
            )
        });
        if let Some(events) = &events {
            events.progress(None, "capability", Some(request.capability.as_str()));
        }
        let result = self.execute_inner(&request, progress).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.finish_journal(&request, &result).await;
        if let Some(events) = &events {
            events.finish(
                result.is_ok(),
                result.as_ref().err().map(ToString::to_string),
            );
        }
        match result {
            Ok(value) => Ok(CapabilityResult {
                result: value,
                duration_ms: Some(duration_ms),
            }),
            Err(error) => Err(error),
        }
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

fn parse_args<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, NodError> {
    serde_json::from_value(args.clone()).map_err(|error| NodError::config(error.to_string()))
}

fn error_code(error: &NodError) -> &str {
    match error {
        NodError::Capability { code, .. } => code,
        NodError::Transport { code, .. } => code,
        NodError::Artifact { code, .. } => code,
        NodError::Policy { code, .. } => code,
        NodError::GitOps { code, .. } => code,
        NodError::ConfigLayer { code, .. } => code,
        NodError::Busy { .. } => "host.busy",
        _ => "internal",
    }
}

fn api_to_nod_error(error: ApiError) -> NodError {
    let detail = error.body.message.clone();
    match error.body.kind {
        ErrorKind::Capability => NodError::capability(error.body.code, detail),
        ErrorKind::Transport => NodError::transport(error.body.code, detail),
        ErrorKind::Conflict => NodError::conflict(detail),
        ErrorKind::Timeout => NodError::timeout(detail),
        ErrorKind::Busy => NodError::busy(detail),
        ErrorKind::Auth => {
            if error.body.code == "control.unauthorized" || error.body.code == "auth.unauthorized" {
                NodError::unauthorized(detail)
            } else {
                NodError::auth(detail)
            }
        }
        ErrorKind::Refused => NodError::policy(error.body.code, detail, error.body.retryable),
        ErrorKind::Unavailable => NodError::unavailable(detail),
        ErrorKind::InvalidInput | ErrorKind::Config | ErrorKind::NotFound => {
            NodError::config(detail)
        }
        ErrorKind::Deployment => NodError::deployment(detail),
        ErrorKind::Evaluation => NodError::evaluation(detail),
        ErrorKind::HealthCheck => NodError::health_check(detail),
        ErrorKind::Secret => NodError::secret(detail),
        ErrorKind::Provider => NodError::provider(detail),
        ErrorKind::RateLimited => NodError::rate_limited(detail, None),
        ErrorKind::Protocol => NodError::transport("transport.protocol", detail),
        ErrorKind::Internal => NodError::internal(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::capability::{
        builtin, CapabilityEnvironment, NodeCapabilityId, NodeCapabilitySet,
    };
    use nod_domain::health::DeploymentReport;
    use nod_domain::health::HealthVerdict;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::sync::Mutex;

    struct NoEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(Vec::new())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            host: &str,
            _: Option<String>,
            _: Option<&'a nod_domain::host::BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Ok(PathBuf::from(format!("/nix/store/{host}-closure")))
        }
    }

    struct FakeDeployer {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DeployerPort for FakeDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(Some(PathBuf::from("/run/current-system")))
        }
        async fn deploy_and_activate(
            &self,
            host: &HostEntity,
            _: &Path,
            action: &str,
            _: bool,
        ) -> Result<DeploymentReport, NodError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("activate:{}:{}", host.name, action));
            Ok(DeploymentReport::healthy())
        }
        async fn rollback(&self, host: &HostEntity) -> Result<(), NodError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("rollback:{}", host.name));
            Ok(())
        }
        async fn observe_health(&self, _: &HostEntity) -> Result<HealthVerdict, NodError> {
            Ok(HealthVerdict::Healthy)
        }
    }

    fn descriptor(enabled: &[&str]) -> NodeDescriptor {
        let config = NodeConfig {
            capabilities: nod_domain::node_config::CapabilitiesConfig {
                enabled: enabled
                    .iter()
                    .map(|id| NodeCapabilityId::parse(id).unwrap())
                    .collect(),
                ..Default::default()
            },
            exec: nod_domain::node_config::ExecConfig {
                command: nod_domain::node_config::ExecCommandConfig {
                    enabled: enabled.contains(&builtin::EXEC_COMMAND),
                    timeout_secs: Some(5),
                },
            },
            ..Default::default()
        };
        let mut env = CapabilityEnvironment {
            nix: true,
            systemd: true,
            root: true,
            network: true,
            arch: "x86_64".into(),
            ..Default::default()
        };
        env.transports.insert("uds".into());
        env.transports.insert("iroh".into());
        if config.exec.command.enabled {
            env.features.insert("exec.command".into());
        }
        if config.artifacts.enabled {
            env.features.insert("artifacts".into());
        }
        config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".into()],
            &NodeCapabilitySet::builtin(),
            &env,
        )
    }

    fn handler(
        deployer: Arc<FakeDeployer>,
        enabled: &[&str],
        enforce: bool,
    ) -> LocalCapabilityHandler {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.keep();
        let ctx = AppContext::new(Arc::new(NoEvaluator), deployer.clone(), deployer)
            .with_state_dir(path.clone());
        LocalCapabilityHandler::new(
            Arc::new(ctx),
            &path,
            &path,
            NodeConfig::default(),
            descriptor(enabled),
        )
        .with_enforce_capabilities(enforce)
        .with_enforce_policy(false)
    }

    fn preload_failed_journal_record(
        handler: &LocalCapabilityHandler,
        request: &CapabilityRequest,
        message: &str,
    ) -> nod_domain::idempotency::OperationRecord {
        let mut journal = handler.journal.load().unwrap();
        let outcome = journal
            .begin(
                &request.operation_id,
                &request.idempotency_key,
                None,
                request.capability.as_str(),
                now(),
            )
            .unwrap();
        assert!(matches!(outcome, JournalOutcome::Accepted(_)));
        journal
            .fail(
                &request.operation_id,
                json!({"code": "store.unavailable", "message": message}),
                now(),
            )
            .unwrap();
        handler.journal.save(&journal).unwrap();
        journal
            .by_operation_id(&request.operation_id)
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn store_pull_capability_forwards_progress_to_capability_callback() {
        use nod_application::store_path::{StoreDistributionOptions, StoreDistributionService};
        use nod_domain::identity::NodeKeypair;
        use nod_domain::ports::store_path::{
            StorePathChunkStream, StorePathManifestStream, StorePathSourcePort,
        };
        use nod_domain::store_path::{
            StoreClosurePage, StoreClosurePageRequest, StorePathChunkRequest, StorePathError,
            StorePathLimits, StorePathManifestRequest, StorePathSource,
        };

        struct OfflineSource;

        #[async_trait]
        impl StorePathSourcePort for OfflineSource {
            async fn fetch_closure_page(
                &self,
                _source: &StorePathSource,
                _request: &StoreClosurePageRequest,
            ) -> Result<StoreClosurePage, StorePathError> {
                Err(StorePathError::Unavailable("source offline".into()))
            }

            async fn open_manifest_stream(
                &self,
                _source: &StorePathSource,
                _request: &StorePathManifestRequest,
                _limits: &StorePathLimits,
            ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
                Err(StorePathError::Unavailable("source offline".into()))
            }

            async fn open_chunk_stream(
                &self,
                _source: &StorePathSource,
                _request: &StorePathChunkRequest,
            ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
                Err(StorePathError::Unavailable("source offline".into()))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state_root = dir.path().join("state");
        let store_root = dir.path().join("store");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&store_root).unwrap();
        let infra = crate::store_path::runtime::StorePathInfrastructure::open(
            Some(store_root),
            &state_root,
            &nod_domain::store_path::StoreStagingLimits {
                min_free_bytes: 0,
                ..Default::default()
            },
            Arc::new(nod_domain::time::now) as crate::store_path::staging::StagingClock,
            0,
        )
        .unwrap();
        let mut ports = infra.ports();
        ports.source = Some(Arc::new(OfflineSource));
        let mut options =
            StoreDistributionOptions::new(NodeKeypair::from_secret_bytes([77; 32]).node_id());
        let source_node_id = NodeKeypair::from_secret_bytes([78; 32]).node_id();
        options.trust.trusted_nodes = vec![source_node_id];
        let service = Arc::new(StoreDistributionService::new(ports, options));
        service.initialize().await.unwrap();

        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let app = Arc::new(
            AppContext::new(Arc::new(NoEvaluator), deployer.clone(), deployer)
                .with_state_dir(dir.path().to_path_buf())
                .with_store_path_service(service),
        );
        let mut config = NodeConfig::default();
        config.capabilities.enabled = vec![NodeCapabilityId::parse(builtin::STORE_PULL).unwrap()];
        let handler = LocalCapabilityHandler::new(
            app,
            dir.path(),
            dir.path(),
            config,
            descriptor(&[builtin::STORE_PULL]),
        )
        .with_enforce_capabilities(true)
        .with_enforce_policy(false)
        .with_journal(false);

        let observed = Arc::new(Mutex::new(
            Vec::<(String, Option<String>, Option<u8>)>::new(),
        ));
        let captured = observed.clone();
        let progress: Option<CapabilityProgressCallback> = Some(Arc::new(
            move |step: &str, message: Option<&str>, percent: Option<u8>| {
                captured.lock().unwrap().push((
                    step.to_string(),
                    message.map(ToOwned::to_owned),
                    percent,
                ));
            },
        ));
        let request = CapabilityRequest::new(
            NodeCapabilityId::parse(builtin::STORE_PULL).unwrap(),
            "local",
            json!({
                "sources": [{
                    "node_id": source_node_id.to_hex(),
                    "ticket": "nod-iroh:v1:test"
                }],
                "root": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target"
            }),
        );
        let error = handler
            .execute_capability(request, progress)
            .await
            .unwrap_err();
        assert!(
            !error.to_string().is_empty(),
            "expected the offline source to fail the pull: {error:?}"
        );
        let observed = observed.lock().unwrap().clone();
        assert!(
            observed.iter().any(|(step, message, _)| {
                step == "discover"
                    && message
                        .as_deref()
                        .is_some_and(|message| !message.is_empty() && message.len() <= 256)
            }),
            "store.pull must forward store-path progress through the capability callback: {observed:?} (error: {error:?})"
        );
    }

    #[tokio::test]
    async fn failed_store_pull_journal_record_retries_while_other_capabilities_replay_failed() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let handler = handler(
            deployer.clone(),
            &[builtin::STORE_PULL, builtin::EXEC_ACTIVATE],
            true,
        );
        let store_pull = NodeCapabilityId::parse(builtin::STORE_PULL).unwrap();
        let pull_request = CapabilityRequest::new(
            store_pull.clone(),
            "local",
            json!({
                "sources": [{
                    "node_id": "a".repeat(64),
                    "ticket": "nod-iroh:v1:test"
                }],
                "root": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target",
                "idempotency_key": "gitops-deploy:target-b:path:digest:sources"
            }),
        )
        .with_idempotency_key("gitops-deploy:target-b:path:digest:sources:local-request");
        let before = preload_failed_journal_record(
            &handler,
            &pull_request,
            "stale recorded store pull failure",
        );

        // A failed store.pull capability record is reopened under the same
        // operation id/idempotency key and re-executed through execute_inner
        // (here it reaches the store service lookup and records the new
        // failure instead of replaying the stale one).
        let error = handler
            .execute_capability(pull_request.clone(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodError::Config { detail }
                    if detail.contains("StoreDistributionService")
            ),
            "{error:?}"
        );
        let journal = handler.journal.load().unwrap();
        assert_eq!(journal.len(), 1, "reopen must reuse the journal entry");
        let record = journal.by_operation_id(&pull_request.operation_id).unwrap();
        assert_eq!(record.state, JournalState::Failed);
        assert_eq!(record.operation_id, before.operation_id);
        assert_eq!(record.idempotency_key, before.idempotency_key);
        assert_eq!(record.peer, before.peer);
        assert_eq!(record.capability, builtin::STORE_PULL);
        assert_eq!(record.result, None);
        let message = record
            .error
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("StoreDistributionService"),
            "re-executed failure must come from the new execution: {message}"
        );
        assert!(
            !message.contains("stale recorded store pull failure"),
            "stale recorded failure must not be replayed: {message}"
        );

        // Completed store.pull records still replay their recorded result
        // without executing again.
        let completed_request = CapabilityRequest::new(store_pull, "local", json!({}))
            .with_idempotency_key("gitops-deploy:target-b:completed:local-request");
        let completed_payload = json!({
            "root": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target",
            "closure_digest": "b".repeat(64),
            "paths_total": 1,
            "paths_imported": 1,
            "idempotent_replay": true
        });
        {
            let mut journal = handler.journal.load().unwrap();
            let outcome = journal
                .begin(
                    &completed_request.operation_id,
                    &completed_request.idempotency_key,
                    None,
                    builtin::STORE_PULL,
                    now(),
                )
                .unwrap();
            assert!(matches!(outcome, JournalOutcome::Accepted(_)));
            journal
                .complete(
                    &completed_request.operation_id,
                    completed_payload.clone(),
                    now(),
                )
                .unwrap();
            handler.journal.save(&journal).unwrap();
        }
        let replayed = handler
            .execute_capability(completed_request, None)
            .await
            .unwrap();
        assert_eq!(replayed.result, completed_payload);
        assert_eq!(replayed.duration_ms, Some(0));

        // Failed records for other capabilities remain fail-closed replays.
        let activate = NodeCapabilityId::parse(builtin::EXEC_ACTIVATE).unwrap();
        let activate_request = CapabilityRequest::new(
            activate,
            "target",
            json!({"host": "target", "closure": "/nix/store/x", "action": "switch"}),
        )
        .with_idempotency_key("gitops-deploy:target-b:activate");
        preload_failed_journal_record(&handler, &activate_request, "recorded activate failure");
        let error = handler
            .execute_capability(activate_request, None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodError::Capability { code, detail }
                    if code.as_str() == "capability.idempotency_replay_failed"
                        && detail.contains("recorded activate failure")
            ),
            "{error:?}"
        );
        assert!(
            deployer.calls.lock().unwrap().is_empty(),
            "failed capability replay must not execute"
        );
    }

    #[tokio::test]
    async fn failed_store_pull_reopen_still_enforces_policy() {
        use nod_domain::governance::PolicyDocument;
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let policy = PolicySet::from_document(
            PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap(),
        );
        let policy_slot = Arc::new(std::sync::RwLock::new(Some(Arc::new(policy))));
        let handler = handler(deployer, &[builtin::STORE_PULL], true)
            .with_enforce_policy(true)
            .with_policy_slot(policy_slot);
        let pull_request = CapabilityRequest::new(
            NodeCapabilityId::parse(builtin::STORE_PULL).unwrap(),
            "local",
            json!({
                "sources": [{
                    "node_id": "a".repeat(64),
                    "ticket": "nod-iroh:v1:test"
                }],
                "root": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target"
            }),
        )
        .with_idempotency_key("gitops-deploy:target-b:policy:local-request");
        preload_failed_journal_record(&handler, &pull_request, "stale policy failure");
        let error = handler
            .execute_capability(pull_request.clone(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodError::Policy { code, .. } if code.as_str() == "policy.denied"
            ),
            "{error:?}"
        );
        let journal = handler.journal.load().unwrap();
        let record = journal.by_operation_id(&pull_request.operation_id).unwrap();
        assert_eq!(record.state, JournalState::Failed);
        let message = record
            .error
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("policy refused") && !message.contains("stale policy failure"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn build_activate_rollback_and_health_handlers_run_locally() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let handler = handler(
            deployer.clone(),
            &[
                builtin::EXEC_BUILD,
                builtin::EXEC_ACTIVATE,
                builtin::EXEC_ROLLBACK,
                builtin::EXEC_HEALTH,
            ],
            true,
        );
        let build = handler
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_BUILD).unwrap(),
                    "target",
                    json!({"flake_path": "/flake", "host_name": "target"}),
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(build.result["closure"], "/nix/store/target-closure");

        let activate = handler
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_ACTIVATE).unwrap(),
                    "target",
                    json!({"host": "target", "closure": "/nix/store/target-closure", "action": "switch"}),
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(activate.result["health"]["verdict"], "healthy");
        handler
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
                    "target",
                    json!({"host": "target"}),
                ),
                None,
            )
            .await
            .unwrap();
        let health = handler
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_HEALTH).unwrap(),
                    "target",
                    json!({"host": "target"}),
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(health.result["health"]["verdict"], "healthy");
        assert_eq!(
            *deployer.calls.lock().unwrap(),
            vec!["activate:target:switch", "rollback:target"]
        );
    }

    #[tokio::test]
    async fn pull_worker_uses_local_policy_and_refuses_denied_permit_before_activation() {
        use nod_application::pull::{PullPermitRuntime, PullPermitWorker};
        use nod_domain::identity::NodeKeypair;
        use nod_domain::node_config::{
            AuthorityConfig, AuthorityKind, GitOpsConfig, GitOpsPullConfig,
        };
        use nod_domain::permit::{
            GitOpsPermit, PullPermitExecutionStatus, PullPermitState, StoreClosureSource,
        };
        use nod_domain::ports::pull_permit::PullPermitStatePort;

        struct MemoryPullStore {
            state: std::sync::Mutex<PullPermitState>,
        }
        #[async_trait]
        impl PullPermitStatePort for MemoryPullStore {
            async fn load(&self) -> Result<Option<PullPermitState>, NodError> {
                Ok(Some(self.state.lock().unwrap().clone()))
            }
            async fn save(&self, state: &PullPermitState) -> Result<(), NodError> {
                *self.state.lock().unwrap() = state.clone();
                Ok(())
            }
        }

        let authority = NodeKeypair::from_secret_bytes([101; 32]);
        let publisher = NodeKeypair::from_secret_bytes([102; 32]);
        let expected = format!("/nix/store/{}", "0".repeat(32) + "-target");
        let mut permit = GitOpsPermit {
            permit_id: "p-policy".into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "target".into(),
            action: nod_domain::node_config::GitOpsPullAction::Switch,
            expected_closure: expected.clone(),
            expected_closure_digest: "b".repeat(64),
            store_sources: vec![StoreClosureSource {
                node_id: publisher.node_id(),
                source_ticket: "nod-iroh:v1:publisher".into(),
            }],
            release_authorization: None,
            authority_epoch: 1,
            sequence: 1,
            tenant: Some("vm".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            expires_at: now() + chrono::Duration::seconds(300),
            nonce: nod_domain::identity::Nonce::from_bytes([9; 32]),
            signer: authority.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        permit.sign(&authority).unwrap();
        let mut state = PullPermitState::new("target");
        state.accept(permit, now());

        let mut config = NodeConfig::default();
        config.capabilities.enabled = [
            builtin::STORE_PULL,
            builtin::EXEC_ACTIVATE,
            builtin::EXEC_ROLLBACK,
            builtin::EXEC_HEALTH,
            builtin::EXEC_STATUS,
        ]
        .iter()
        .map(|capability| NodeCapabilityId::parse(capability).unwrap())
        .collect();
        config.store.trust.trusted_nodes = vec![publisher.node_id()];
        config.gitops = Some(GitOpsConfig {
            pull: GitOpsPullConfig {
                enabled: true,
                actions: vec![nod_domain::node_config::GitOpsPullAction::Switch],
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
        let capabilities = NodeCapabilitySet::builtin();
        let mut environment = CapabilityEnvironment {
            nix: true,
            systemd: true,
            root: true,
            network: true,
            arch: "x86_64".into(),
            ..Default::default()
        };
        environment.features.insert("artifacts".into());
        environment.transports.insert("iroh".into());
        let mut node_descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".into()],
            &capabilities,
            &environment,
        );
        node_descriptor.node_id = "d".repeat(64);

        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let app = Arc::new(
            AppContext::new(Arc::new(NoEvaluator), deployer.clone(), deployer.clone())
                .with_state_dir(path.clone())
                .with_node_config(config.clone()),
        );
        let policy = PolicySet::from_document(
            nod_domain::governance::PolicyDocument::from_toml_str(
                "version = 1\ndefault = \"deny\"\n",
            )
            .unwrap(),
        );
        let policy_slot = Arc::new(std::sync::RwLock::new(Some(Arc::new(policy))));
        let handler: Arc<dyn CapabilityExecutorPort> = Arc::new(
            LocalCapabilityHandler::new(app.clone(), &path, &path, config, node_descriptor)
                .with_enforce_capabilities(true)
                .with_enforce_policy(true)
                .with_policy_slot(policy_slot)
                .with_journal(false),
        );
        let store = Arc::new(MemoryPullStore {
            state: std::sync::Mutex::new(state),
        });
        let runtime = PullPermitRuntime::new(
            store.clone(),
            "target",
            vec![nod_domain::node_config::GitOpsPullAction::Switch],
        );
        let worker = PullPermitWorker::new(app, runtime, handler);
        assert_eq!(worker.process_pending().await.unwrap(), 1);
        assert!(
            deployer.calls.lock().unwrap().is_empty(),
            "denied permit must never activate"
        );
        let stored = store.load().await.unwrap().unwrap();
        assert!(stored.pending.is_empty());
        assert_eq!(stored.results[0].status, PullPermitExecutionStatus::Failed);
        assert_eq!(stored.results[0].stage, "policy");
        assert!(stored.results[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("policy.denied"));
    }

    #[tokio::test]
    async fn exec_build_batch_returns_per_target_results_and_builder_provenance() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let handler = handler(deployer, &[builtin::EXEC_BUILD], true);
        let result = handler
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_BUILD).unwrap(),
                    "target",
                    json!({
                        "flake_path": "/flake",
                        "requests": [
                            {"target": "a", "closure_attr": "#a"},
                            {"target": "b", "closure_attr": "#b"}
                        ]
                    }),
                ),
                None,
            )
            .await
            .unwrap()
            .result;
        let results = result["results"].as_array().expect("results array");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["target"], "a");
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["closure"], "/nix/store/a-closure");
        assert!(results[0].get("builder_node_id").is_some());
        assert!(result.get("builder_node_id").is_some());

        let mismatch = handler
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_BUILD).unwrap(),
                    "target",
                    json!({
                        "flake_path": "/flake",
                        "requests": [{
                            "target": "a",
                            "closure_attr": "#a",
                            "declared": {
                                "target": "a",
                                "drv_path": "/nix/store/a.drv",
                                "out_path": "/nix/store/unexpected"
                            }
                        }]
                    }),
                ),
                None,
            )
            .await
            .unwrap()
            .result;
        let entry = &mismatch["results"][0];
        assert_eq!(entry["ok"], false);
        assert!(entry["error"]
            .as_str()
            .unwrap()
            .contains("declared output path"));
    }

    #[tokio::test]
    async fn exec_command_is_disabled_by_default_and_requires_explicit_capability() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let disabled = handler(deployer, &[builtin::EXEC_STATUS], true);
        let error = disabled
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_COMMAND).unwrap(),
                    "local",
                    json!({"argv": ["true"]}),
                ),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.unavailable")
        );

        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let enabled = handler(deployer, &[builtin::EXEC_COMMAND], true);
        let error = enabled
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_COMMAND).unwrap(),
                    "local",
                    json!({"argv": ["true"]}),
                ),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.precondition")
        );
    }

    #[tokio::test]
    async fn idempotent_replay_returns_recorded_result_without_reexecuting() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let handler = handler(deployer.clone(), &[builtin::EXEC_ACTIVATE], true);
        let request = CapabilityRequest::new(
            NodeCapabilityId::parse(builtin::EXEC_ACTIVATE).unwrap(),
            "target",
            json!({"host": "target", "closure": "/nix/store/x", "action": "switch"}),
        )
        .with_idempotency_key("same-key");
        let first = handler
            .execute_capability(request.clone(), None)
            .await
            .unwrap();
        let second = handler.execute_capability(request, None).await.unwrap();
        assert_eq!(first.result, second.result);
        assert_eq!(deployer.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn interrupted_in_progress_operation_is_recovered_after_daemon_restart() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let handler = handler(deployer.clone(), &[builtin::EXEC_ACTIVATE], true);
        let request = CapabilityRequest::new(
            NodeCapabilityId::parse(builtin::EXEC_ACTIVATE).unwrap(),
            "target",
            json!({"host": "target", "closure": "/nix/store/x", "action": "switch"}),
        )
        .with_idempotency_key("permit-restart-key");
        {
            let mut journal = handler.journal.load().unwrap();
            let outcome = journal
                .begin(
                    &request.operation_id,
                    &request.idempotency_key,
                    None,
                    builtin::EXEC_ACTIVATE,
                    now(),
                )
                .unwrap();
            assert!(matches!(outcome, JournalOutcome::Accepted(_)));
            handler.journal.save(&journal).unwrap();
        }
        let conflict = handler
            .execute_capability(request.clone(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(conflict, NodError::Conflict { .. }),
            "{conflict:?}"
        );
        assert_eq!(handler.recover_interrupted_operations().await.unwrap(), 1);
        let replayed = handler.execute_capability(request, None).await.unwrap();
        assert_eq!(replayed.result["health"]["verdict"], "healthy");
        assert_eq!(deployer.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unavailable_capability_is_a_typed_error() {
        let deployer = Arc::new(FakeDeployer {
            calls: Mutex::new(Vec::new()),
        });
        let disabled = handler(deployer, &[builtin::EXEC_STATUS], true);
        let error = disabled
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_BUILD).unwrap(),
                    "target",
                    json!({}),
                ),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.unavailable")
        );
    }
}
