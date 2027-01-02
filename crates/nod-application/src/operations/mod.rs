//! Typed application operations: the single implementation behind CLI, MCP
//! and daemon control adapters.
//!
//! Each catalog capability has one typed input, one typed output and one async
//! function. Operations compose existing use cases and ports; they never
//! import concrete infrastructure adapters.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::AppContext;
use crate::contract::ApiError;
use crate::governance::{
    evaluate_policy_with_config, evaluate_principal_policy_with_config, PolicyPermit,
};
use crate::selection::{
    resolve_targets, DefaultScope, TargetAxes, TargetRequirement, TargetSelection,
};
use nod_domain::actor::Actor;
use nod_domain::errors::NodError;
use nod_domain::governance::{ConfigPolicySubject, PolicyHost, PolicySet};
use nod_domain::host::HostEntity;
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::ports::coordinator::CoordinatorSnapshotStorePort;
use nod_domain::ports::daemon_control::DaemonControlPort;
use nod_domain::ports::system::{DefaultSystemPort, SystemPort};
use nod_domain::store_path::StorePathCancellation;
use nod_domain::time::{now, Timestamp};
use nod_domain::trust::{ApprovalAssertion, Principal};
use nod_domain::watch::SyncOptions;

pub mod approval;
pub mod audit;
pub mod authority;
pub mod build;
pub mod cache;
pub mod capabilities;
pub mod config;
pub mod coordinator;
pub mod daemon;
pub mod dispatch;
pub mod enrollment;
pub mod fleet;
pub mod inputs;
pub mod integration;
pub mod store;
pub mod sync;

pub use crate::catalog::validate_scope;
pub use inputs::{DaemonTarget, SyncRunInput, TargetScope};

/// Shared context passed to every operation.
#[derive(Clone)]
pub struct OperationsContext {
    app: Option<Arc<AppContext>>,
    flake_path: PathBuf,
    verbose: bool,
    daemon: Option<Arc<dyn DaemonControlPort>>,
    sync_defaults: SyncOptions,
    integration_config: Option<PathBuf>,
    integration_state_dir: PathBuf,
    actor: Option<Actor>,
    principal: Option<Principal>,
    approval_assertion: Option<ApprovalAssertion>,
    policy: Option<Arc<PolicySet>>,
    approvals: Option<Arc<dyn ApprovalStorePort>>,
    coordinator_snapshot_store: Option<Arc<dyn CoordinatorSnapshotStorePort>>,
    state_dir: PathBuf,
    system: Option<Arc<dyn SystemPort>>,
    store_path_cancellation: Option<StorePathCancellation>,
    features: crate::config_layer::FeatureSet,
    audit_store: Option<Arc<dyn nod_domain::ports::audit_store::AuditStorePort>>,
    enrollment_service: Option<Arc<crate::enrollment::EnrollmentService>>,
}

/// Default shared governance state directory (`/var/lib/nod`).
///
/// Environment resolution happens in the infrastructure adapter bound as
/// [`SystemPort`]; this constant is the pure fallback for contexts without a
/// system adapter.
pub fn default_state_dir() -> PathBuf {
    PathBuf::from("/var/lib/nod")
}

/// Resolves `NOD_STATE_DIR` from an explicit environment value; empty means
/// unset. Kept pure so tests can check the fallback without mutating the
/// process environment.
pub fn state_dir_from_env(value: Option<std::ffi::OsString>) -> PathBuf {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/nod"))
}

fn sync_defaults_for(state_dir: &Path) -> SyncOptions {
    SyncOptions {
        state_dir: state_dir.to_path_buf(),
        ..Default::default()
    }
}

impl OperationsContext {
    /// Builds a context over a seeded application context and flake root.
    pub fn new(app: Arc<AppContext>, flake_path: impl Into<PathBuf>) -> Self {
        let system = app.system();
        let state_dir = app.state_dir().unwrap_or_else(|| system.state_dir());
        let features = app.features();
        let audit_store = app.audit_store().ok();
        let enrollment_service = app.enrollment_service();
        Self {
            actor: app.actor(),
            principal: None,
            approval_assertion: None,
            policy: app.policy(),
            approvals: app.approvals(),
            coordinator_snapshot_store: app.coordinator_snapshot_store(),
            state_dir: state_dir.clone(),
            app: Some(app),
            flake_path: flake_path.into(),
            verbose: false,
            daemon: None,
            sync_defaults: sync_defaults_for(&state_dir),
            integration_config: None,
            integration_state_dir: state_dir,
            system: Some(system),
            store_path_cancellation: None,
            features,
            audit_store,
            enrollment_service,
        }
    }

    /// Builds a context with no application bindings (for catalog-only calls).
    pub fn bare(flake_path: impl Into<PathBuf>) -> Self {
        let state_dir = default_state_dir();
        Self {
            app: None,
            flake_path: flake_path.into(),
            verbose: false,
            daemon: None,
            sync_defaults: sync_defaults_for(&state_dir),
            integration_config: None,
            integration_state_dir: state_dir.clone(),
            actor: None,
            principal: None,
            approval_assertion: None,
            policy: None,
            approvals: None,
            coordinator_snapshot_store: None,
            state_dir,
            system: None,
            store_path_cancellation: None,
            features: crate::config_layer::FeatureSet::none(),
            audit_store: None,
            enrollment_service: None,
        }
    }

    /// Binds a signed audit store for operations executed on a bare context.
    pub fn with_audit_store(
        mut self,
        store: Option<Arc<dyn nod_domain::ports::audit_store::AuditStorePort>>,
    ) -> Self {
        self.audit_store = store;
        self
    }

    /// The bound audit store, when configured.
    pub fn audit_store_opt(
        &self,
    ) -> Option<Arc<dyn nod_domain::ports::audit_store::AuditStorePort>> {
        self.audit_store
            .clone()
            .or_else(|| self.app.as_ref().and_then(|app| app.audit_store().ok()))
    }

    /// Binds the coordinator enrollment service used by enrollment operations.
    pub fn with_enrollment_service(
        mut self,
        service: Option<Arc<crate::enrollment::EnrollmentService>>,
    ) -> Self {
        self.enrollment_service = service;
        self
    }

    /// The bound coordinator enrollment service, when available.
    pub fn enrollment_service_opt(&self) -> Option<Arc<crate::enrollment::EnrollmentService>> {
        self.enrollment_service
            .clone()
            .or_else(|| self.app.as_ref().and_then(|app| app.enrollment_service()))
    }

    /// Resolves the coordinator enrollment service or reports it disabled.
    pub fn enrollment_service(
        &self,
    ) -> Result<Arc<crate::enrollment::EnrollmentService>, ApiError> {
        self.enrollment_service_opt().ok_or_else(|| {
            ApiError::from(NodError::enrollment(
                nod_domain::enrollment::EnrollmentError::Disabled,
            ))
        })
    }

    /// Binds a cooperative store-path cancellation token for this operation
    /// context (for example CLI Ctrl-C or an adapter-owned cancel handle).
    pub fn with_store_path_cancellation(mut self, cancellation: StorePathCancellation) -> Self {
        self.store_path_cancellation = Some(cancellation);
        self
    }

    /// Returns the bound store-path cancellation token or a fresh one.
    pub fn store_path_cancellation(&self) -> StorePathCancellation {
        self.store_path_cancellation.clone().unwrap_or_default()
    }

    /// Resolves the application context or reports it is unbound.
    pub fn app(&self) -> Result<Arc<AppContext>, ApiError> {
        self.app
            .clone()
            .ok_or_else(|| ApiError::config("no application context is bound"))
    }

    /// The application context when bound.
    pub fn app_opt(&self) -> Option<Arc<AppContext>> {
        self.app.clone()
    }

    /// Flake root this operation works on.
    pub fn flake_path(&self) -> &Path {
        &self.flake_path
    }

    /// Whether verbose diagnostics are requested.
    pub fn verbose(&self) -> bool {
        self.verbose
    }

    /// Sets verbose mode.
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    /// Binds a daemon control client.
    pub fn with_daemon(mut self, daemon: Arc<dyn DaemonControlPort>) -> Self {
        self.daemon = Some(daemon);
        self
    }

    /// Resolves the daemon control client or reports it is unavailable.
    pub fn daemon(&self) -> Result<Arc<dyn DaemonControlPort>, ApiError> {
        self.daemon
            .clone()
            .ok_or_else(|| ApiError::daemon_unavailable("no daemon control client is bound"))
    }

    /// Sets the default sync options used by sync operations.
    pub fn with_sync_defaults(mut self, defaults: SyncOptions) -> Self {
        self.sync_defaults = defaults;
        self
    }

    /// The default sync options.
    pub fn sync_defaults(&self) -> &SyncOptions {
        &self.sync_defaults
    }

    /// Overrides the provider configuration file path.
    pub fn with_integration_config(mut self, config: Option<PathBuf>) -> Self {
        self.integration_config = config;
        self
    }

    /// The provider configuration file path, when one was given.
    pub fn integration_config(&self) -> Option<&Path> {
        self.integration_config.as_deref()
    }

    /// Sets the provider state directory.
    pub fn with_integration_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.integration_state_dir = state_dir;
        self
    }

    /// The provider state directory.
    pub fn integration_state_dir(&self) -> &Path {
        &self.integration_state_dir
    }

    /// Sets the authenticated actor for policy, approvals and audit.
    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.actor = Some(actor);
        self
    }

    /// Binds a principal (local, platform or peer) for policy evaluation.
    pub fn with_principal(mut self, principal: Option<Principal>) -> Self {
        self.principal = principal;
        self
    }

    /// The bound principal, when the operation carries an actor chain.
    pub fn principal(&self) -> Option<&Principal> {
        self.principal.as_ref()
    }

    /// Binds a verified platform-signed approval assertion for the operation.
    pub fn with_approval_assertion(mut self, assertion: Option<ApprovalAssertion>) -> Self {
        self.approval_assertion = assertion;
        self
    }

    /// The bound approval assertion, when present.
    pub fn approval_assertion(&self) -> Option<ApprovalAssertion> {
        self.approval_assertion.clone()
    }

    /// The effective actor for this operation.
    pub fn actor(&self) -> Actor {
        if let Some(principal) = &self.principal {
            return principal.as_actor().unwrap_or_default();
        }
        self.actor
            .clone()
            .or_else(|| self.app.as_ref().and_then(|app| app.actor()))
            .unwrap_or_default()
    }

    /// Sets the governance policy document.
    pub fn with_policy(mut self, policy: Option<Arc<PolicySet>>) -> Self {
        self.policy = policy;
        self
    }

    /// The active policy document, when loaded.
    pub fn policy(&self) -> Option<Arc<PolicySet>> {
        self.policy.clone()
    }

    /// Sets the approval store used by destructive operations.
    pub fn with_approvals(mut self, approvals: Option<Arc<dyn ApprovalStorePort>>) -> Self {
        self.approvals = approvals;
        self
    }

    /// The approval store, when bound.
    pub fn approvals(&self) -> Option<Arc<dyn ApprovalStorePort>> {
        self.approvals.clone()
    }

    /// Binds the coordinator snapshot store used by status operations.
    pub fn with_coordinator_snapshot_store(
        mut self,
        store: Option<Arc<dyn CoordinatorSnapshotStorePort>>,
    ) -> Self {
        self.coordinator_snapshot_store = store;
        self
    }

    /// The coordinator snapshot store, when bound.
    pub fn coordinator_snapshot_store(&self) -> Option<Arc<dyn CoordinatorSnapshotStorePort>> {
        self.coordinator_snapshot_store.clone().or_else(|| {
            self.app
                .as_ref()
                .and_then(|app| app.coordinator_snapshot_store())
        })
    }

    /// Sets the shared governance state directory.
    ///
    /// Also points the sync defaults and provider state at the same directory
    /// so operations cannot accidentally read/write a different state root.
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = state_dir.clone();
        self.integration_state_dir = state_dir.clone();
        self.sync_defaults.state_dir = state_dir;
        self
    }

    /// The shared governance state directory.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Binds the enabled feature set.
    pub fn with_features(mut self, features: crate::config_layer::FeatureSet) -> Self {
        self.features = features;
        self
    }

    /// The enabled feature set.
    pub fn features(&self) -> crate::config_layer::FeatureSet {
        self.features
    }

    /// Resolves the configuration-layer service from the bound app context.
    pub fn config_layer(&self) -> Result<Arc<crate::config_layer::ConfigLayerService>, ApiError> {
        self.app
            .as_ref()
            .and_then(|app| app.config_layer())
            .ok_or_else(|| ApiError::from(NodError::missing_binding("ConfigLayerService")))
    }

    /// Binds the host system identity/defaults adapter.
    pub fn with_system(mut self, system: Arc<dyn SystemPort>) -> Self {
        self.system = Some(system);
        self
    }

    /// Resolves the host system identity/defaults adapter.
    pub fn system(&self) -> Arc<dyn SystemPort> {
        self.system
            .clone()
            .or_else(|| self.app.as_ref().map(|app| app.system()))
            .unwrap_or_else(|| Arc::new(DefaultSystemPort))
    }

    /// This machine's hostname from the bound system adapter.
    pub fn local_hostname(&self) -> String {
        self.system().hostname()
    }

    /// Local daemon socket path from the bound system adapter.
    pub fn local_daemon_socket(&self) -> String {
        self.system().daemon_socket()
    }

    /// The policy's approver patterns (empty when no policy is loaded).
    pub fn approvers(&self) -> Vec<String> {
        self.policy
            .as_ref()
            .map(|policy| policy.approvers().to_vec())
            .unwrap_or_default()
    }

    /// Authorizes one operation against the bound policy.
    ///
    /// Returns a permit carrying the actor and constraints; policy denials map
    /// to the stable `policy.*` API errors.
    pub fn authorize(
        &self,
        capability: &str,
        hosts: &[PolicyHost],
        now: Timestamp,
    ) -> Result<PolicyPermit, ApiError> {
        self.authorize_candidates(&[capability], hosts, now)
    }

    /// Authorizes one operation against the bound policy using any of the
    /// supplied capability aliases (for example node capability and catalog
    /// capability). Remote node/platform principals require an explicit grant.
    pub fn authorize_candidates(
        &self,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        now: Timestamp,
    ) -> Result<PolicyPermit, ApiError> {
        self.authorize_candidates_with_config(capabilities, hosts, None, now)
    }

    /// Authorizes one operation with an optional Policy v2 config subject.
    pub fn authorize_candidates_with_config(
        &self,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        config: Option<&ConfigPolicySubject>,
        now: Timestamp,
    ) -> Result<PolicyPermit, ApiError> {
        if let Some(principal) = &self.principal {
            evaluate_principal_policy_with_config(
                principal,
                self.policy.as_deref(),
                capabilities,
                hosts,
                config,
                now,
            )
            .map_err(ApiError::from)
        } else {
            evaluate_policy_with_config(
                &self.actor(),
                self.policy.as_deref(),
                capabilities.first().copied().unwrap_or_default(),
                hosts,
                config,
                now,
            )
            .map_err(ApiError::from)
        }
    }

    /// Authorizes a config operation with its resolved Policy v2 subject.
    pub fn authorize_config_subject(
        &self,
        capability: &str,
        subject: &ConfigPolicySubject,
    ) -> Result<PolicyPermit, ApiError> {
        self.authorize_config_subject_at(capability, subject, now())
    }

    /// Authorizes a config operation with an explicit evaluation time.
    pub fn authorize_config_subject_at(
        &self,
        capability: &str,
        subject: &ConfigPolicySubject,
        now: Timestamp,
    ) -> Result<PolicyPermit, ApiError> {
        self.authorize_candidates_with_config(&[capability], &[], Some(subject), now)
    }

    /// Whether any loaded policy document is version 2 or newer.
    pub fn policy_uses_v2(&self) -> bool {
        self.policy
            .as_ref()
            .is_some_and(|policy| policy.has_v2_document())
    }

    /// Whether a restricted Policy v2 rule (surfaces/option_paths) matches
    /// this actor and capability.
    pub fn policy_requires_config_subject(&self, capability: &str) -> bool {
        self.policy
            .as_ref()
            .is_some_and(|policy| policy.config_subject_required(&self.actor(), capability))
    }

    /// Checks daemon-backed audit availability before a destructive mutation.
    pub async fn preflight_audit(&self) -> Result<(), ApiError> {
        if let Some(store) = &self.audit_store {
            return store.preflight().await.map_err(ApiError::from);
        }
        if let Some(app) = &self.app {
            return app.preflight_audit().await.map_err(ApiError::from);
        }
        Ok(())
    }
}

/// Authorizes a config operation against the bound Policy v2 subject.
///
/// Step 1 of config authorization: v1 documents ignore the subject and decide
/// exactly like the hostless capability authorization used before CFG-5a.
pub fn authorize_config_subject(
    ctx: &OperationsContext,
    capability: &str,
    subject: &ConfigPolicySubject,
) -> Result<PolicyPermit, ApiError> {
    ctx.authorize_config_subject(capability, subject)
}

/// Discovers hosts from the operation context's flake.
pub(crate) async fn discover_hosts(ctx: &OperationsContext) -> Result<Vec<HostEntity>, ApiError> {
    let app = ctx.app()?;
    let hosts = app
        .evaluator()
        .discover_hosts_degraded(ctx.flake_path(), ctx.verbose())
        .await?;
    let Some(store) = app.config_store_opt() else {
        return Ok(hosts);
    };
    let mut merged = Vec::with_capacity(hosts.len());
    for host in hosts {
        merged.push(store.apply_to(host).await?);
    }
    Ok(merged)
}

/// Selects hosts using the shared selector semantics.
pub(crate) fn select_hosts(
    ctx: &OperationsContext,
    hosts: Vec<HostEntity>,
    scope: &TargetScope,
    default_scope: DefaultScope,
    requirement: TargetRequirement,
) -> Vec<HostEntity> {
    let hostname = ctx.local_hostname();
    resolve_targets(
        hosts,
        &hostname,
        TargetAxes {
            target: scope.target.as_deref(),
            tag: scope.tag.as_deref(),
            role: scope.role.as_deref(),
            all: scope.all,
            scope: default_scope,
        },
        requirement,
    )
}

/// Builds the typed unmatched-selection error for a scope.
pub(crate) fn unmatched_scope_error(scope: &TargetScope) -> ApiError {
    let target = scope.target.as_deref().unwrap_or("local");
    match TargetSelection::unmatched(target, scope.tag.as_deref(), scope.role.as_deref()) {
        NodError::Config { detail } => ApiError::scope_unknown_host(detail),
        other => ApiError::scope_unknown_host(other.to_string()),
    }
}

/// Requires a non-empty selection.
pub(crate) fn require_selected(
    selected: Vec<HostEntity>,
    scope: &TargetScope,
) -> Result<Vec<HostEntity>, ApiError> {
    if selected.is_empty() {
        Err(unmatched_scope_error(scope))
    } else {
        Ok(selected)
    }
}

/// Applies the config store's merged overrides to each host.
pub(crate) async fn apply_config_to_hosts(
    ctx: &OperationsContext,
    hosts: Vec<HostEntity>,
) -> Result<Vec<HostEntity>, ApiError> {
    let store = ctx.app()?.config_store()?;
    let mut staged = Vec::with_capacity(hosts.len());
    for host in hosts {
        staged.push(store.apply_to(host).await?);
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_dir_from_env_handles_value_empty_and_unset() {
        assert_eq!(
            state_dir_from_env(Some("/srv/nod-state".into())),
            PathBuf::from("/srv/nod-state")
        );
        assert_eq!(
            state_dir_from_env(Some("".into())),
            PathBuf::from("/var/lib/nod")
        );
        assert_eq!(state_dir_from_env(None), PathBuf::from("/var/lib/nod"));
    }

    #[test]
    fn with_state_dir_aligns_governance_sync_and_integration_state() {
        let shared = PathBuf::from("/srv/shared-nod-state");
        let ctx = OperationsContext::bare("/flake").with_state_dir(shared.clone());
        assert_eq!(ctx.state_dir(), shared.as_path());
        assert_eq!(ctx.integration_state_dir(), shared.as_path());
        assert_eq!(ctx.sync_defaults().state_dir, shared);
    }
}
