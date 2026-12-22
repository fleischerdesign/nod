//! AppContext: dependency-injection container resolving ports for use cases.
//!
//! Presentation seeds the context (ADR-001); Application never imports
//! concrete adapters. Optional services resolve through `Result` so an
//! unregistered binding surfaces as `NodError::config`.

use std::sync::Arc;

use crate::artifacts::ArtifactService;
use nod_domain::actor::Actor;
use nod_domain::errors::NodError;
use nod_domain::governance::PolicySet;
use nod_domain::host::{HostEntity, SshProfile};
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::closure_diff::ClosureDiffPort;
use nod_domain::ports::config_store::ConfigStorePort;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::ports::events::EventSink;
use nod_domain::ports::flake::FlakePort;
use nod_domain::ports::git::GitPort;
use nod_domain::ports::health_checker::HealthCheckerPort;
use nod_domain::ports::input_files::InputFilePort;
use nod_domain::ports::process::ProcessRunnerPort;
use nod_domain::ports::provider_runtime::{
    ProviderDeclarationPort, ProviderFactoryPort, ProviderStatePort,
};
use nod_domain::ports::provisioner::ProvisionerPort;
use nod_domain::ports::secret::SecretPort;
use nod_domain::ports::store::StorePort;
use nod_domain::ports::sync_lock::SyncLockPort;
use nod_domain::ports::sync_state::SyncStatePort;
use nod_domain::ports::system::{DefaultSystemPort, SystemPort};

/// Resolves every port a use case may need from one seeded container.
#[derive(Clone)]
pub struct AppContext {
    evaluator: Arc<dyn EvaluatorPort>,
    local_deployer: Arc<dyn DeployerPort>,
    ssh_deployer: Arc<dyn DeployerPort>,
    health_checker: Option<Arc<dyn HealthCheckerPort>>,
    config_store: Option<Arc<dyn ConfigStorePort>>,
    audit_store: Option<Arc<dyn AuditStorePort>>,
    flake_port: Option<Arc<dyn FlakePort>>,
    local_store: Option<Arc<dyn StorePort>>,
    ssh_store: Option<Arc<dyn StorePort>>,
    secret_port: Option<Arc<dyn SecretPort>>,
    provisioner_port: Option<Arc<dyn ProvisionerPort>>,
    git_port: Option<Arc<dyn GitPort>>,
    sync_state: Option<Arc<dyn SyncStatePort>>,
    event_sink: Option<Arc<dyn EventSink>>,
    closure_diff: Option<Arc<dyn ClosureDiffPort>>,
    sync_lock: Option<Arc<dyn SyncLockPort>>,
    provider_declarations: Option<Arc<dyn ProviderDeclarationPort>>,
    provider_state: Option<Arc<dyn ProviderStatePort>>,
    provider_factory: Option<Arc<dyn ProviderFactoryPort>>,
    process_runner: Option<Arc<dyn ProcessRunnerPort>>,
    input_files: Option<Arc<dyn InputFilePort>>,
    system: Option<Arc<dyn SystemPort>>,
    actor: Option<Actor>,
    policy: Option<Arc<PolicySet>>,
    approvals: Option<Arc<dyn ApprovalStorePort>>,
    artifact_service: Option<Arc<ArtifactService>>,
    state_dir: Option<std::path::PathBuf>,
}

impl AppContext {
    /// Creates a context with the mandatory ports. Optional services are
    /// left unregistered until configured via `with_*` helpers.
    pub fn new(
        evaluator: Arc<dyn EvaluatorPort>,
        local_deployer: Arc<dyn DeployerPort>,
        ssh_deployer: Arc<dyn DeployerPort>,
    ) -> Self {
        Self {
            evaluator,
            local_deployer,
            ssh_deployer,
            health_checker: None,
            config_store: None,
            audit_store: None,
            flake_port: None,
            local_store: None,
            ssh_store: None,
            secret_port: None,
            provisioner_port: None,
            git_port: None,
            sync_state: None,
            event_sink: None,
            closure_diff: None,
            sync_lock: None,
            provider_declarations: None,
            provider_state: None,
            provider_factory: None,
            process_runner: None,
            input_files: None,
            system: None,
            actor: None,
            policy: None,
            approvals: None,
            artifact_service: None,
            state_dir: None,
        }
    }

    /// Resolves the evaluator port.
    pub fn evaluator(&self) -> Arc<dyn EvaluatorPort> {
        self.evaluator.clone()
    }

    /// Resolves the deployer matching the host's *activation locality*: this machine and
    /// targets whose modality reconciles from here are deployed locally, everyone else over
    /// SSH.
    ///
    /// `host.is_self` alone would answer a different question - a device is not this machine
    /// and is still deployed here - which is why the question has a name of its own.
    pub fn deployer_for(&self, host: &HostEntity) -> Arc<dyn DeployerPort> {
        if host.activation_executes_locally() {
            self.local_deployer.clone()
        } else {
            self.ssh_deployer.clone()
        }
    }

    /// Resolves the *effective* connection profile for `host` (ADR-007, AC1).
    ///
    /// With a bound [`ConfigStorePort`] this is the full four-tier resolved
    /// profile from `config_store.resolve(host)`. Without one it falls back to
    /// [`SshProfile::for_host(host)`] — a deliberate, documented *primitive*
    /// (non-resolved) profile for dependency-free contexts (tests, standalone
    /// `ssh`/`exec` when no config store is wired). The fallback is explicit
    /// and documented, never a silent widening.
    pub async fn resolved_profile(&self, host: &HostEntity) -> Result<SshProfile, NodError> {
        match &self.config_store {
            Some(store) => store.resolve(host).await,
            None => Ok(SshProfile::for_host(host)),
        }
    }

    /// Registers a health checker.
    pub fn with_health_checker(mut self, value: Arc<dyn HealthCheckerPort>) -> Self {
        self.health_checker = Some(value);
        self
    }

    /// Resolves the health checker, or raises a config error when missing.
    pub fn health_checker(&self) -> Result<Arc<dyn HealthCheckerPort>, NodError> {
        self.health_checker
            .clone()
            .ok_or_else(|| NodError::missing_binding("HealthCheckerPort"))
    }

    /// The health checker when one is registered; otherwise `None` (fleet
    /// verification is skipped for hosts whose adapter is absent).
    pub fn health_checker_opt(&self) -> Option<Arc<dyn HealthCheckerPort>> {
        self.health_checker.clone()
    }

    /// Registers a config store.
    pub fn with_config_store(mut self, value: Arc<dyn ConfigStorePort>) -> Self {
        self.config_store = Some(value);
        self
    }

    /// Resolves the config store, or raises a config error when missing.
    pub fn config_store(&self) -> Result<Arc<dyn ConfigStorePort>, NodError> {
        self.config_store
            .clone()
            .ok_or_else(|| NodError::missing_binding("ConfigStorePort"))
    }

    /// Registers an audit store.
    pub fn with_audit_store(mut self, value: Arc<dyn AuditStorePort>) -> Self {
        self.audit_store = Some(value);
        self
    }

    /// Resolves the audit store, or raises a config error when missing.
    pub fn audit_store(&self) -> Result<Arc<dyn AuditStorePort>, NodError> {
        self.audit_store
            .clone()
            .ok_or_else(|| NodError::missing_binding("AuditStorePort"))
    }

    /// Checks that the audit store is usable before a destructive mutation.
    /// A context without an audit binding is treated as standalone.
    pub async fn preflight_audit(&self) -> Result<(), NodError> {
        match &self.audit_store {
            Some(store) => store.preflight().await,
            None => Ok(()),
        }
    }

    /// Registers the Git port used by the reconciler.
    pub fn with_git_port(mut self, value: Arc<dyn GitPort>) -> Self {
        self.git_port = Some(value);
        self
    }

    /// Resolves the Git port, or raises a config error when missing.
    pub fn git_port(&self) -> Result<Arc<dyn GitPort>, NodError> {
        self.git_port
            .clone()
            .ok_or_else(|| NodError::missing_binding("GitPort"))
    }

    /// Registers the reconciler state store.
    pub fn with_sync_state(mut self, value: Arc<dyn SyncStatePort>) -> Self {
        self.sync_state = Some(value);
        self
    }

    /// Resolves the reconciler state store, or raises a config error when missing.
    pub fn sync_state(&self) -> Result<Arc<dyn SyncStatePort>, NodError> {
        self.sync_state
            .clone()
            .ok_or_else(|| NodError::missing_binding("SyncStatePort"))
    }

    /// Registers a flake port.
    pub fn with_flake_port(mut self, value: Arc<dyn FlakePort>) -> Self {
        self.flake_port = Some(value);
        self
    }

    /// Resolves the flake port, or raises a config error when missing.
    pub fn flake_port(&self) -> Result<Arc<dyn FlakePort>, NodError> {
        self.flake_port
            .clone()
            .ok_or_else(|| NodError::missing_binding("FlakePort"))
    }

    /// Registers the local and SSH store management ports.
    pub fn with_stores(mut self, local: Arc<dyn StorePort>, ssh: Arc<dyn StorePort>) -> Self {
        self.local_store = Some(local);
        self.ssh_store = Some(ssh);
        self
    }

    /// Resolves the store port matching the host's activation locality: the closure of a
    /// locally activated target is built and read here, every other target's over SSH.
    pub fn store_for(&self, host: &HostEntity) -> Result<Arc<dyn StorePort>, NodError> {
        let store = if host.activation_executes_locally() {
            self.local_store.as_ref()
        } else {
            self.ssh_store.as_ref()
        };
        store
            .cloned()
            .ok_or_else(|| NodError::missing_binding("StorePort"))
    }

    /// Registers the secret management port.
    pub fn with_secret_port(mut self, value: Arc<dyn SecretPort>) -> Self {
        self.secret_port = Some(value);
        self
    }

    /// Resolves the secret management port, or raises a config error when missing.
    pub fn secret_port(&self) -> Result<Arc<dyn SecretPort>, NodError> {
        self.secret_port
            .clone()
            .ok_or_else(|| NodError::missing_binding("SecretPort"))
    }

    /// Registers the provisioner port.
    pub fn with_provisioner_port(mut self, value: Arc<dyn ProvisionerPort>) -> Self {
        self.provisioner_port = Some(value);
        self
    }

    /// Resolves the provisioner port, or raises a config error when missing.
    pub fn provisioner_port(&self) -> Result<Arc<dyn ProvisionerPort>, NodError> {
        self.provisioner_port
            .clone()
            .ok_or_else(|| NodError::missing_binding("ProvisionerPort"))
    }

    /// Registers the optional event sink.
    pub fn with_event_sink(mut self, value: Arc<dyn EventSink>) -> Self {
        self.event_sink = Some(value);
        self
    }

    /// The bound event sink, when one is registered.
    pub fn event_sink(&self) -> Option<Arc<dyn EventSink>> {
        self.event_sink.clone()
    }

    /// Registers the closure diff adapter used by `fleet_diff`.
    pub fn with_closure_diff(mut self, value: Arc<dyn ClosureDiffPort>) -> Self {
        self.closure_diff = Some(value);
        self
    }

    /// Resolves the closure diff adapter, or raises a config error when missing.
    pub fn closure_diff(&self) -> Result<Arc<dyn ClosureDiffPort>, NodError> {
        self.closure_diff
            .clone()
            .ok_or_else(|| NodError::missing_binding("ClosureDiffPort"))
    }

    /// Registers the reconciler lock adapter.
    pub fn with_sync_lock(mut self, value: Arc<dyn SyncLockPort>) -> Self {
        self.sync_lock = Some(value);
        self
    }

    /// Resolves the reconciler lock adapter, or raises a config error when missing.
    pub fn sync_lock(&self) -> Result<Arc<dyn SyncLockPort>, NodError> {
        self.sync_lock
            .clone()
            .ok_or_else(|| NodError::missing_binding("SyncLockPort"))
    }

    /// Registers the provider declaration adapter.
    pub fn with_provider_declarations(mut self, value: Arc<dyn ProviderDeclarationPort>) -> Self {
        self.provider_declarations = Some(value);
        self
    }

    /// Resolves the provider declaration adapter, or raises a config error when missing.
    pub fn provider_declarations(&self) -> Result<Arc<dyn ProviderDeclarationPort>, NodError> {
        self.provider_declarations
            .clone()
            .ok_or_else(|| NodError::missing_binding("ProviderDeclarationPort"))
    }

    /// Registers the provider state adapter.
    pub fn with_provider_state(mut self, value: Arc<dyn ProviderStatePort>) -> Self {
        self.provider_state = Some(value);
        self
    }

    /// Resolves the provider state adapter, or raises a config error when missing.
    pub fn provider_state(&self) -> Result<Arc<dyn ProviderStatePort>, NodError> {
        self.provider_state
            .clone()
            .ok_or_else(|| NodError::missing_binding("ProviderStatePort"))
    }

    /// Registers the provider session factory used by reconcile/adopt/rollback.
    pub fn with_provider_factory(mut self, value: Arc<dyn ProviderFactoryPort>) -> Self {
        self.provider_factory = Some(value);
        self
    }

    /// Resolves the provider session factory, or raises a config error when missing.
    pub fn provider_factory(&self) -> Result<Arc<dyn ProviderFactoryPort>, NodError> {
        self.provider_factory
            .clone()
            .ok_or_else(|| NodError::missing_binding("ProviderFactoryPort"))
    }

    /// Registers the subprocess runner used by sync planning and hooks.
    pub fn with_process_runner(mut self, value: Arc<dyn ProcessRunnerPort>) -> Self {
        self.process_runner = Some(value);
        self
    }

    /// The bound subprocess runner, when one is registered.
    pub fn process_runner_opt(&self) -> Option<Arc<dyn ProcessRunnerPort>> {
        self.process_runner.clone()
    }

    /// Registers the operator-input file reader.
    pub fn with_input_files(mut self, value: Arc<dyn InputFilePort>) -> Self {
        self.input_files = Some(value);
        self
    }

    /// Resolves the operator-input file reader, or raises a config error when missing.
    pub fn input_files(&self) -> Result<Arc<dyn InputFilePort>, NodError> {
        self.input_files
            .clone()
            .ok_or_else(|| NodError::missing_binding("InputFilePort"))
    }

    /// Registers the host system identity/defaults adapter.
    pub fn with_system(mut self, value: Arc<dyn SystemPort>) -> Self {
        self.system = Some(value);
        self
    }

    /// Resolves the host system identity/defaults adapter.
    ///
    /// Dependency-free test contexts fall back to the pure defaults so the
    /// application layer never reads the OS environment directly.
    pub fn system(&self) -> Arc<dyn SystemPort> {
        self.system
            .clone()
            .unwrap_or_else(|| Arc::new(DefaultSystemPort))
    }

    /// Binds the authenticated actor for policy, approvals and audit.
    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.actor = Some(actor);
        self
    }

    /// The bound actor, when one was set.
    pub fn actor(&self) -> Option<Actor> {
        self.actor.clone()
    }

    /// Binds a governance policy document.
    pub fn with_policy(mut self, policy: Option<Arc<PolicySet>>) -> Self {
        self.policy = policy;
        self
    }

    /// The bound policy document, when one was loaded.
    pub fn policy(&self) -> Option<Arc<PolicySet>> {
        self.policy.clone()
    }

    /// Binds the approval store used by destructive operations.
    pub fn with_approvals(mut self, approvals: Option<Arc<dyn ApprovalStorePort>>) -> Self {
        self.approvals = approvals;
        self
    }

    /// The bound approval store, when one was configured.
    pub fn approvals(&self) -> Option<Arc<dyn ApprovalStorePort>> {
        self.approvals.clone()
    }

    /// Binds the shared governance/state directory.
    pub fn with_state_dir(mut self, state_dir: std::path::PathBuf) -> Self {
        self.state_dir = Some(state_dir);
        self
    }

    /// The bound shared state directory, when one was set.
    pub fn state_dir(&self) -> Option<std::path::PathBuf> {
        self.state_dir.clone()
    }

    /// Binds the local artifact/store service.
    pub fn with_artifact_service(mut self, service: Arc<ArtifactService>) -> Self {
        self.artifact_service = Some(service);
        self
    }

    /// Resolves the local artifact/store service.
    pub fn artifact_service(&self) -> Result<Arc<ArtifactService>, NodError> {
        self.artifact_service
            .clone()
            .ok_or_else(|| NodError::missing_binding("ArtifactService"))
    }

    /// The local artifact/store service, when bound.
    pub fn artifact_service_opt(&self) -> Option<Arc<ArtifactService>> {
        self.artifact_service.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::config::{FleetDefaults, HostOverrides};
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::{BuilderHost, SshProfile};
    use std::path::{Path, PathBuf};

    mock! {
        FakeEvaluator {}
        #[async_trait]
        impl EvaluatorPort for FakeEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
        }
    }

    mock! {
        FakeDeployer {}
        #[async_trait]
        impl DeployerPort for FakeDeployer {
            async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;
            async fn current_closure(&self, host: &HostEntity, profile: &SshProfile) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, profile: &SshProfile, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity, profile: &SshProfile) -> Result<(), NodError>;
        }
    }

    mock! {
        FakeConfigStore {}
        #[async_trait]
        impl ConfigStorePort for FakeConfigStore {
            async fn resolve(&self, host: &HostEntity) -> Result<SshProfile, NodError>;
            async fn host_overrides(&self, name: &str) -> Result<HostOverrides, NodError>;
            async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError>;
            async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError>;
        }
    }

    mock! {
        FakeHealthChecker {}
        #[async_trait]
        impl HealthCheckerPort for FakeHealthChecker {
            async fn verify_health(&self, host: &HostEntity) -> Result<bool, NodError>;
        }
    }

    mock! {
        FakeAuditStore {}
        #[async_trait]
        impl AuditStorePort for FakeAuditStore {
            async fn record(&self, entry: nod_domain::audit::AuditEntry) -> Result<(), NodError>;
            async fn entries(&self, host: Option<String>, limit: Option<usize>) -> Result<Vec<nod_domain::audit::AuditEntry>, NodError>;
        }
    }

    /// Fresh evaluator and two distinct deployer slots for dependency-free
    /// contexts. The application layer never imports concrete adapters
    /// (ADR-001); tests bind mock ports instead.
    fn dependencies() -> (MockFakeEvaluator, MockFakeDeployer, MockFakeDeployer) {
        (
            MockFakeEvaluator::new(),
            MockFakeDeployer::new(),
            MockFakeDeployer::new(),
        )
    }

    #[test]
    fn default_resolution_resolves_distinct_deployers_by_target() {
        let (eval, local, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh));
        let local = HostEntity::new("jello", "jello-machine", true);
        let remote = HostEntity::new("atlas", "10.0.0.8", false);
        let local_d = ctx.deployer_for(&local);
        let remote_d = ctx.deployer_for(&remote);
        assert!(
            !Arc::ptr_eq(&local_d, &remote_d),
            "local and ssh deployers must be distinct bindings"
        );
    }

    #[test]
    fn unknown_service_is_a_config_error() {
        let (eval, local, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh));
        let err = ctx.config_store().err().unwrap();
        assert!(matches!(err, NodError::Config { .. }));
        assert!(err.to_string().contains("ConfigStorePort"));
    }

    #[tokio::test]
    async fn overriding_a_port_dispatchs_to_the_mock() {
        let mut mock_eval = MockFakeEvaluator::new();
        let hosts = vec![HostEntity::new("atlas", "10.0.0.8", false)];
        mock_eval
            .expect_discover_hosts()
            .times(1)
            .returning(move |_, _| Ok(hosts.clone()));

        let ctx = AppContext::new(
            Arc::new(mock_eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        );

        let resolved = ctx
            .evaluator()
            .discover_hosts(Path::new("/tmp/flake"), true)
            .await
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "atlas");
    }

    #[tokio::test]
    async fn local_host_probes_through_local_deployer_without_ssh() {
        let mut local = MockFakeDeployer::new();
        local
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(true));
        let (eval, _, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh));
        let host = HostEntity::new("jello", "jello-machine", true);
        let is_up = ctx
            .deployer_for(&host)
            .check_reachability(&host)
            .await
            .unwrap();
        assert!(is_up, "local deployer probes reachability without SSH");
    }

    #[tokio::test]
    async fn resolved_profile_without_a_config_store_falls_back_to_primitive() {
        let (eval, local, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh));
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let profile = ctx.resolved_profile(&host).await.unwrap();
        assert_eq!(profile, SshProfile::for_host(&host));
    }

    #[tokio::test]
    async fn resolved_profile_with_a_config_store_returns_the_store_resolution() {
        let mut config = MockFakeConfigStore::new();
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let expected = SshProfile::new("philipp", 2200)
            .with_identity_file(std::path::PathBuf::from("/tmp/id_rsa"))
            .with_proxy_jump("bastion");
        let expected_c = expected.clone();
        config
            .expect_resolve()
            .times(1)
            .returning(move |_| Ok(expected_c.clone()));

        let (eval, local, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh))
            .with_config_store(Arc::new(config));

        let profile = ctx.resolved_profile(&host).await.unwrap();
        assert_eq!(profile, expected);
    }

    #[tokio::test]
    async fn resolved_profile_feeds_the_shared_argument_builder_exactly() {
        // AC7 regression: the profile that resolved_profile returns (here from
        // a bound store) is exactly the profile the shared build_ssh_args
        // consumes, so identity/proxy/port flow to the SSH transport verbatim.
        let mut config = MockFakeConfigStore::new();
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        config.expect_resolve().times(1).returning(|_| {
            Ok(SshProfile::new("philipp", 2200)
                .with_identity_file(std::path::PathBuf::from("/tmp/id_rsa"))
                .with_proxy_jump("bastion")
                .with_extra_ssh_arg("-o KeepAlive=1".to_string()))
        });

        let (eval, local, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh))
            .with_config_store(Arc::new(config));

        let profile = ctx.resolved_profile(&host).await.unwrap();
        let args = nod_domain::ssh_args::build_ssh_args(
            &profile,
            &host.target_host,
            false,
            &["true".to_string()],
        );
        assert_eq!(
            args,
            [
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPath=/tmp/nod-ssh-%r@%h:%p",
                "-o",
                "ControlPersist=60s",
                "-p",
                "2200",
                "-i",
                "/tmp/id_rsa",
                "-J",
                "bastion",
                "-o KeepAlive=1",
                "philipp@10.0.0.8",
                "true"
            ]
        );
    }

    #[tokio::test]
    async fn optional_services_register_and_dispatch_to_their_mocks() {
        let mut config = MockFakeConfigStore::new();
        config
            .expect_resolve()
            .times(1)
            .returning(move |host| Ok(SshProfile::for_host(host)));

        let mut health = MockFakeHealthChecker::new();
        health
            .expect_verify_health()
            .times(1)
            .returning(move |_| Ok(true));

        let mut audit = MockFakeAuditStore::new();
        audit.expect_record().times(1).returning(move |_| Ok(()));

        let (eval, local, ssh) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh))
            .with_config_store(Arc::new(config))
            .with_health_checker(Arc::new(health))
            .with_audit_store(Arc::new(audit));

        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let profile = ctx.config_store().unwrap().resolve(&host).await.unwrap();
        assert_eq!(profile.user(), "root");
        assert!(!profile.sudo());

        let healthy = ctx
            .health_checker()
            .unwrap()
            .verify_health(&host)
            .await
            .unwrap();
        assert!(healthy);

        let recorded = ctx
            .audit_store()
            .unwrap()
            .record(nod_domain::audit::AuditEntry::new(
                &host.name,
                nod_domain::audit::AuditOperation::Deploy,
                "completed",
            ))
            .await;
        assert!(recorded.is_ok());
    }

    struct RecordingSink {
        events: std::sync::Mutex<Vec<nod_domain::event::Event>>,
    }

    impl nod_domain::ports::events::EventSink for RecordingSink {
        fn emit(&self, event: nod_domain::event::Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[test]
    fn event_sink_is_optional_and_bindable() {
        let (eval, local, ssh) = dependencies();
        let bare = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh));
        assert!(bare.event_sink().is_none());

        let (eval, local, ssh) = dependencies();
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh))
            .with_event_sink(sink.clone());
        let bound = ctx.event_sink().expect("sink is bound");
        bound.emit(nod_domain::event::Event::DaemonPaused {});
        assert_eq!(sink.events.lock().unwrap().len(), 1);
    }
}
