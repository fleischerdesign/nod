//! AppContext: dependency-injection container resolving ports for use cases.
//!
//! Presentation seeds the context (ADR-001); Application never imports
//! concrete adapters. Optional services resolve through `Result` so an
//! unregistered binding surfaces as `NodError::config`.

use std::sync::Arc;

use crate::artifacts::ArtifactService;
use crate::cache::CacheService;
use crate::cache_peer::CachePeerService;
use crate::execution::ExecutionRouter;
use crate::store_path::StoreDistributionService;
use nod_domain::actor::Actor;
use nod_domain::cache::CacheNamespace;
use nod_domain::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
use nod_domain::errors::NodError;
use nod_domain::governance::PolicySet;
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::node_config::{GitOpsBuildConfig, NodeConfig};
use nod_domain::permit::{GitOpsPermit, GitOpsPermitAck, StoreClosureSource};
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::boot_assessment::BootAssessmentStatePort;
use nod_domain::ports::boot_loader::BootLoaderPort;
use nod_domain::ports::build::{
    BuildAdapterRegistryPort, BuildCampaignLockPort, BuildCampaignStatePort,
    BuildContentTransferPort, BuildTransportPort,
};
use nod_domain::ports::capability_executor::CapabilityExecutorPort;
use nod_domain::ports::capability_executor::CapabilityProgressCallback;
use nod_domain::ports::closure_diff::ClosureDiffPort;
use nod_domain::ports::config_store::ConfigStorePort;
use nod_domain::ports::coordinator::CoordinatorSnapshotStorePort;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::ports::events::EventSink;
use nod_domain::ports::flake::FlakePort;
use nod_domain::ports::git::GitPort;
use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
use nod_domain::ports::health_checker::HealthCheckerPort;
use nod_domain::ports::input_files::InputFilePort;
use nod_domain::ports::integration_runtime::{
    IntegrationDeclarationPort, IntegrationStatePort, ProviderFactoryPort,
};
use nod_domain::ports::iso_builder::IsoBuilderPort;
use nod_domain::ports::local_rollback::LocalRollbackStatePort;
use nod_domain::ports::process::ProcessRunnerPort;
use nod_domain::ports::pull_permit::PullPermitStatePort;
use nod_domain::ports::release_authorization::{
    ReleaseAuthorizationDirectoryPort, ReleaseAuthorizationStatePort,
};
use nod_domain::ports::secret::SecretPort;
use nod_domain::ports::shutdown::ShutdownPort;
use nod_domain::ports::store::StorePort;
use nod_domain::ports::sync_lock::{RuntimeLockPort, SyncLockPort};
use nod_domain::ports::sync_state::SyncStatePort;
use nod_domain::ports::system::{DefaultSystemPort, SystemPort};
use nod_domain::ports::topology_renderer::TopologyRendererPort;

/// Resolves every port a use case may need from one seeded container.
#[derive(Clone)]
pub struct AppContext {
    evaluator: Arc<dyn EvaluatorPort>,
    local_deployer: Arc<dyn DeployerPort>,
    remote_deployer: Arc<dyn DeployerPort>,
    health_checker: Option<Arc<dyn HealthCheckerPort>>,
    config_store: Option<Arc<dyn ConfigStorePort>>,
    audit_store: Option<Arc<dyn AuditStorePort>>,
    flake_port: Option<Arc<dyn FlakePort>>,
    local_store: Option<Arc<dyn StorePort>>,
    remote_store: Option<Arc<dyn StorePort>>,
    secret_port: Option<Arc<dyn SecretPort>>,
    iso_builder: Option<Arc<dyn IsoBuilderPort>>,
    topology_renderer: Option<Arc<dyn TopologyRendererPort>>,
    git_port: Option<Arc<dyn GitPort>>,
    sync_state: Option<Arc<dyn SyncStatePort>>,
    gitops_rollout: Option<Arc<dyn GitOpsRolloutStatePort>>,
    pull_permit_state: Option<Arc<dyn PullPermitStatePort>>,
    release_authorization_state: Option<Arc<dyn ReleaseAuthorizationStatePort>>,
    release_authorization_directory: Option<Arc<dyn ReleaseAuthorizationDirectoryPort>>,
    local_rollback_state: Option<Arc<dyn LocalRollbackStatePort>>,
    boot_assessment_state: Option<Arc<dyn BootAssessmentStatePort>>,
    boot_loader: Option<Arc<dyn BootLoaderPort>>,
    event_sink: Option<Arc<dyn EventSink>>,
    closure_diff: Option<Arc<dyn ClosureDiffPort>>,
    sync_lock: Option<Arc<dyn SyncLockPort>>,
    runtime_lock: Option<Arc<dyn RuntimeLockPort>>,
    integration_declarations: Option<Arc<dyn IntegrationDeclarationPort>>,
    integration_state: Option<Arc<dyn IntegrationStatePort>>,
    provider_factory: Option<Arc<dyn ProviderFactoryPort>>,
    process_runner: Option<Arc<dyn ProcessRunnerPort>>,
    input_files: Option<Arc<dyn InputFilePort>>,
    system: Option<Arc<dyn SystemPort>>,
    actor: Option<Actor>,
    policy: Option<Arc<PolicySet>>,
    approvals: Option<Arc<dyn ApprovalStorePort>>,
    coordinator_snapshot_store: Option<Arc<dyn CoordinatorSnapshotStorePort>>,
    artifact_service: Option<Arc<ArtifactService>>,
    store_path_service: Option<Arc<StoreDistributionService>>,
    cache_service: Option<Arc<CacheService>>,
    cache_peer_service: Option<Arc<CachePeerService>>,
    cache_namespace: Option<CacheNamespace>,
    cache_http_listen: Option<String>,
    capability_executor: Option<Arc<dyn CapabilityExecutorPort>>,
    execution_router: Option<Arc<ExecutionRouter>>,
    state_dir: Option<std::path::PathBuf>,
    build_config: Option<GitOpsBuildConfig>,
    node_config: Option<NodeConfig>,
    build_state_store: Option<Arc<dyn BuildCampaignStatePort>>,
    build_lock: Option<Arc<dyn BuildCampaignLockPort>>,
    build_artifacts: Option<Arc<dyn BuildContentTransferPort>>,
    build_transport: Option<Arc<dyn BuildTransportPort>>,
    build_registry: Option<Arc<dyn BuildAdapterRegistryPort>>,
    build_coordinator: Option<Arc<crate::build_campaign::BuildCampaignCoordinator>>,
    node_keypair: Option<Arc<nod_domain::identity::NodeKeypair>>,
    shutdown: Option<Arc<dyn ShutdownPort>>,
    features: crate::config_layer::FeatureSet,
    config_layer: Option<Arc<crate::config_layer::ConfigLayerService>>,
    config_apply_gate: nod_domain::config_layer::ConfigApplyGate,
    enrollment_service: Option<Arc<crate::enrollment::EnrollmentService>>,
}

impl AppContext {
    /// Creates a context with the mandatory ports. Optional services are
    /// left unregistered until configured via `with_*` helpers.
    pub fn new(
        evaluator: Arc<dyn EvaluatorPort>,
        local_deployer: Arc<dyn DeployerPort>,
        remote_deployer: Arc<dyn DeployerPort>,
    ) -> Self {
        Self {
            evaluator,
            local_deployer,
            remote_deployer,
            health_checker: None,
            config_store: None,
            audit_store: None,
            flake_port: None,
            local_store: None,
            remote_store: None,
            secret_port: None,
            iso_builder: None,
            topology_renderer: None,
            git_port: None,
            sync_state: None,
            gitops_rollout: None,
            pull_permit_state: None,
            release_authorization_state: None,
            release_authorization_directory: None,
            local_rollback_state: None,
            boot_assessment_state: None,
            boot_loader: None,
            event_sink: None,
            closure_diff: None,
            sync_lock: None,
            runtime_lock: None,
            integration_declarations: None,
            integration_state: None,
            provider_factory: None,
            process_runner: None,
            input_files: None,
            system: None,
            actor: None,
            policy: None,
            approvals: None,
            coordinator_snapshot_store: None,
            artifact_service: None,
            store_path_service: None,
            cache_service: None,
            cache_peer_service: None,
            cache_namespace: None,
            cache_http_listen: None,
            capability_executor: None,
            execution_router: None,
            state_dir: None,
            build_config: None,
            node_config: None,
            build_state_store: None,
            build_lock: None,
            build_artifacts: None,
            build_transport: None,
            build_registry: None,
            build_coordinator: None,
            node_keypair: None,
            shutdown: None,
            features: crate::config_layer::FeatureSet::none(),
            config_layer: None,
            config_apply_gate: nod_domain::config_layer::ConfigApplyGate::Off,
            enrollment_service: None,
        }
    }

    /// Binds the coordinator enrollment service used by enrollment operations.
    pub fn with_enrollment_service(
        mut self,
        service: Option<Arc<crate::enrollment::EnrollmentService>>,
    ) -> Self {
        self.enrollment_service = service;
        self
    }

    /// The bound coordinator enrollment service, when configured.
    pub fn enrollment_service(&self) -> Option<Arc<crate::enrollment::EnrollmentService>> {
        self.enrollment_service.clone()
    }

    /// Resolves the evaluator port.
    pub fn evaluator(&self) -> Arc<dyn EvaluatorPort> {
        self.evaluator.clone()
    }

    /// Resolves the deployer matching the host's *activation locality*: this
    /// machine is deployed locally; every other host is routed through the
    /// capability execution router / remote node peer.
    pub fn deployer_for(&self, host: &HostEntity) -> Arc<dyn DeployerPort> {
        if host.is_self {
            self.local_deployer.clone()
        } else {
            self.remote_deployer.clone()
        }
    }

    /// The local deployer adapter bound to this context.
    pub fn local_deployer(&self) -> Arc<dyn DeployerPort> {
        self.local_deployer.clone()
    }

    /// Builds a host's toplevel closure through the execution router when one
    /// is bound, otherwise through the local evaluator.
    pub async fn build_toplevel_for(
        &self,
        host: &HostEntity,
        flake_path: &std::path::Path,
        closure_attr: Option<String>,
        builder: Option<&BuilderHost>,
        verbose: bool,
    ) -> Result<std::path::PathBuf, NodError> {
        if let Some(router) = &self.execution_router {
            return router
                .build_toplevel_for(host, flake_path, closure_attr, builder, verbose)
                .await;
        }
        self.evaluator
            .build_toplevel(flake_path, &host.name, closure_attr, builder, verbose)
            .await
    }

    /// Resolves a batch of declared closures without building them.
    pub async fn resolve_closures(
        &self,
        flake_path: &std::path::Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
        self.evaluator
            .resolve_closures(flake_path, requests, verbose)
            .await
    }

    /// Realizes a batch of closures. A configured remote builder is reached
    /// through its `exec.build` capability on the execution router; without a
    /// router (embedded tests/adapters) the evaluator handles the batch.
    pub async fn realize_closures(
        &self,
        flake_path: &std::path::Path,
        requests: &[ClosureRequest],
        builder: Option<&BuilderHost>,
        verbose: bool,
    ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
        if let (Some(router), Some(builder)) = (&self.execution_router, builder) {
            let mut prepared = requests.to_vec();
            let missing: Vec<usize> = prepared
                .iter()
                .enumerate()
                .filter_map(|(index, request)| request.declared.is_none().then_some(index))
                .collect();
            if missing.is_empty() {
                return router
                    .realize_closures_on_builder(builder, flake_path, &prepared, verbose)
                    .await;
            }
            let subset: Vec<ClosureRequest> = missing
                .iter()
                .map(|index| prepared[*index].clone())
                .collect();
            let mut resolution_errors: std::collections::HashMap<String, NodError> =
                std::collections::HashMap::new();
            match self
                .evaluator
                .resolve_closures(flake_path, &subset, verbose)
                .await
            {
                Ok(results) => {
                    let mut by_target: std::collections::HashMap<
                        String,
                        Result<DeclaredClosure, NodError>,
                    > = results
                        .into_iter()
                        .map(|result| (result.target, result.result))
                        .collect();
                    for index in missing {
                        let target = prepared[index].target.clone();
                        match by_target.remove(&target) {
                            Some(Ok(declared)) => prepared[index].declared = Some(declared),
                            Some(Err(error)) => {
                                resolution_errors.insert(target, error);
                            }
                            None => {
                                resolution_errors.insert(
                                    target.clone(),
                                    NodError::internal(format!(
                                        "closure resolution returned no result for '{target}'"
                                    )),
                                );
                            }
                        }
                    }
                }
                Err(error) => {
                    for index in missing {
                        resolution_errors.insert(prepared[index].target.clone(), error.clone());
                    }
                }
            }
            if resolution_errors.is_empty() {
                return router
                    .realize_closures_on_builder(builder, flake_path, &prepared, verbose)
                    .await;
            }
            let work: Vec<ClosureRequest> = prepared
                .iter()
                .filter(|request| !resolution_errors.contains_key(&request.target))
                .cloned()
                .collect();
            let router_results = if work.is_empty() {
                Vec::new()
            } else {
                router
                    .realize_closures_on_builder(builder, flake_path, &work, verbose)
                    .await?
            };
            let mut by_target: std::collections::HashMap<
                String,
                Result<RealizedClosure, NodError>,
            > = router_results
                .into_iter()
                .map(|result| (result.target, result.result))
                .collect();
            let mut results = Vec::with_capacity(requests.len());
            for request in requests {
                let result = if let Some(error) = resolution_errors.remove(&request.target) {
                    Err(error)
                } else {
                    by_target.remove(&request.target).unwrap_or_else(|| {
                        Err(NodError::internal(format!(
                            "closure realization returned no result for '{}'",
                            request.target
                        )))
                    })
                };
                results.push(TargetResult {
                    target: request.target.clone(),
                    result,
                });
            }
            return Ok(results);
        }
        self.evaluator
            .realize_closures(flake_path, requests, builder, verbose)
            .await
    }

    /// Whether `host` is the local machine or advertises the build capability
    /// through its node descriptor. Used to preserve target-side self builds
    /// when no configured builder is present.
    pub async fn host_supports_build(&self, host: &HostEntity) -> Result<bool, NodError> {
        if host.is_self {
            return Ok(true);
        }
        if let Some(router) = &self.execution_router {
            return router
                .host_supports_capability(host, nod_domain::capability::builtin::EXEC_BUILD)
                .await;
        }
        Ok(false)
    }

    /// Ensures a realized closure is on the target before activation using the
    /// bound execution router's distribution trust plan (no-op for local-only
    /// contexts and mock deployers).
    pub async fn prepare_closure_for(
        &self,
        host: &HostEntity,
        closure: &nod_domain::closure::RealizedClosure,
    ) -> Result<(), NodError> {
        self.prepare_closure_for_with_peers(host, closure, &[])
            .await
    }

    /// Like [`Self::prepare_closure_for`] with optional trusted earlier-wave
    /// store peers appended as fallback sources.
    pub async fn prepare_closure_for_with_peers(
        &self,
        host: &HostEntity,
        closure: &nod_domain::closure::RealizedClosure,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<(), NodError> {
        if let Some(router) = &self.execution_router {
            return router
                .distribute_closure_with_peers(host, closure, earlier_sources)
                .await;
        }
        Ok(())
    }

    /// Prepares ordered store-path sources for a pull-permit target.
    pub async fn prepare_store_sources(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
    ) -> Result<Vec<StoreClosureSource>, NodError> {
        self.prepare_store_sources_with_peers(host, closure, &[])
            .await
    }

    /// Like [`Self::prepare_store_sources`] with optional trusted earlier-wave
    /// store peers appended as fallback sources.
    pub async fn prepare_store_sources_with_peers(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<Vec<StoreClosureSource>, NodError> {
        let router = self.execution_router.as_ref().ok_or_else(|| {
            NodError::capability(
                "capability.unavailable",
                "pull permits require a closure-capable execution router",
            )
        })?;
        router
            .prepare_store_sources_with_peers(host, closure, earlier_sources)
            .await
    }

    /// Like [`Self::prepare_store_sources_with_peers`] and also returns the
    /// pinned closure digest required by a v2 pull permit.
    pub async fn prepare_store_sources_with_digest(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<(String, Vec<StoreClosureSource>), NodError> {
        let router = self.execution_router.as_ref().ok_or_else(|| {
            NodError::capability(
                "capability.unavailable",
                "pull permits require a closure-capable execution router",
            )
        })?;
        router
            .prepare_store_sources_with_digest(host, closure, earlier_sources)
            .await
    }

    /// Issues and signs a pull permit through the bound execution router.
    pub fn issue_pull_permit(
        &self,
        host: &HostEntity,
        draft: crate::rollout::PullPermitDraft,
    ) -> Result<GitOpsPermit, NodError> {
        let router = self.execution_router.as_ref().ok_or_else(|| {
            NodError::gitops(
                "gitops.permit_signer_unavailable",
                "pull permits require a node execution router with a signing keypair",
            )
        })?;
        router.issue_pull_permit(host, draft)
    }

    /// Sends a signed pull permit to `host`.
    pub async fn send_gitops_permit(
        &self,
        host: &HostEntity,
        permit: GitOpsPermit,
    ) -> Result<GitOpsPermitAck, NodError> {
        let router = self.execution_router.as_ref().ok_or_else(|| {
            NodError::capability(
                "capability.unavailable",
                "pull permits require an execution router",
            )
        })?;
        router.send_pull_permit(host, permit).await
    }

    /// Routes a capability call for `host` through the bound execution router.
    pub async fn execute_capability_for(
        &self,
        host: &HostEntity,
        capability: &str,
        arguments: serde_json::Value,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<serde_json::Value, NodError> {
        let router = self.execution_router.as_ref().ok_or_else(|| {
            NodError::capability(
                "capability.unavailable",
                "no capability execution router is bound",
            )
        })?;
        let capability = nod_domain::capability::NodeCapabilityId::parse(capability)
            .map_err(|error| NodError::config(error.to_string()))?;
        router
            .execute_for_host(host, capability, arguments, progress)
            .await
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

    /// The config store when one is registered (build placement uses it for
    /// the optional `.nod.toml` tier).
    pub fn config_store_opt(&self) -> Option<Arc<dyn ConfigStorePort>> {
        self.config_store.clone()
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

    /// Registers the shared GitOps rollout state store.
    pub fn with_gitops_rollout(mut self, value: Arc<dyn GitOpsRolloutStatePort>) -> Self {
        self.gitops_rollout = Some(value);
        self
    }

    /// The shared GitOps rollout state store, when bound.
    pub fn gitops_rollout(&self) -> Option<Arc<dyn GitOpsRolloutStatePort>> {
        self.gitops_rollout.clone()
    }

    /// Registers the target-private pull permit state store.
    pub fn with_pull_permit_state(mut self, value: Arc<dyn PullPermitStatePort>) -> Self {
        self.pull_permit_state = Some(value);
        self
    }

    /// The target-private pull permit state store, when bound.
    pub fn pull_permit_state(&self) -> Option<Arc<dyn PullPermitStatePort>> {
        self.pull_permit_state.clone()
    }

    /// Registers the target-private release authorization state store.
    pub fn with_release_authorization_state(
        mut self,
        value: Arc<dyn ReleaseAuthorizationStatePort>,
    ) -> Self {
        self.release_authorization_state = Some(value);
        self
    }

    /// The target-private release authorization state store, when bound.
    pub fn release_authorization_state(&self) -> Option<Arc<dyn ReleaseAuthorizationStatePort>> {
        self.release_authorization_state.clone()
    }

    /// Registers the coordinator-side authorization directory loader.
    pub fn with_release_authorization_directory(
        mut self,
        value: Arc<dyn ReleaseAuthorizationDirectoryPort>,
    ) -> Self {
        self.release_authorization_directory = Some(value);
        self
    }

    /// The coordinator-side authorization directory loader, when bound.
    pub fn release_authorization_directory(
        &self,
    ) -> Option<Arc<dyn ReleaseAuthorizationDirectoryPort>> {
        self.release_authorization_directory.clone()
    }

    /// Registers the target-private local rollback state store.
    pub fn with_local_rollback_state(mut self, value: Arc<dyn LocalRollbackStatePort>) -> Self {
        self.local_rollback_state = Some(value);
        self
    }

    /// The target-private local rollback state store, when bound.
    pub fn local_rollback_state(&self) -> Option<Arc<dyn LocalRollbackStatePort>> {
        self.local_rollback_state.clone()
    }

    /// Registers the target-private boot assessment state store.
    pub fn with_boot_assessment_state(mut self, value: Arc<dyn BootAssessmentStatePort>) -> Self {
        self.boot_assessment_state = Some(value);
        self
    }

    /// The target-private boot assessment state store, when bound.
    pub fn boot_assessment_state(&self) -> Option<Arc<dyn BootAssessmentStatePort>> {
        self.boot_assessment_state.clone()
    }

    /// Registers the local boot loader environment port.
    pub fn with_boot_loader(mut self, value: Arc<dyn BootLoaderPort>) -> Self {
        self.boot_loader = Some(value);
        self
    }

    /// The local boot loader environment port, when bound.
    pub fn boot_loader(&self) -> Option<Arc<dyn BootLoaderPort>> {
        self.boot_loader.clone()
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

    /// Registers the local and remote store management ports.
    pub fn with_stores(mut self, local: Arc<dyn StorePort>, remote: Arc<dyn StorePort>) -> Self {
        self.local_store = Some(local);
        self.remote_store = Some(remote);
        self
    }

    /// Resolves the store port matching the host's activation locality: the
    /// closure of a locally activated target is read here; remote hosts are
    /// routed through the capability execution router.
    pub fn store_for(&self, host: &HostEntity) -> Result<Arc<dyn StorePort>, NodError> {
        let store = if host.is_self {
            self.local_store.as_ref()
        } else {
            self.remote_store.as_ref()
        };
        store
            .cloned()
            .ok_or_else(|| NodError::missing_binding("StorePort"))
    }

    /// The local store management adapter, when bound.
    pub fn local_store_opt(&self) -> Option<Arc<dyn StorePort>> {
        self.local_store.clone()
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

    /// Registers the ISO/image builder port.
    pub fn with_iso_builder(mut self, value: Arc<dyn IsoBuilderPort>) -> Self {
        self.iso_builder = Some(value);
        self
    }

    /// Resolves the ISO/image builder port, or raises a config error when missing.
    pub fn iso_builder(&self) -> Result<Arc<dyn IsoBuilderPort>, NodError> {
        self.iso_builder
            .clone()
            .ok_or_else(|| NodError::missing_binding("IsoBuilderPort"))
    }

    /// Registers the topology/inventory renderer registry.
    pub fn with_topology_renderer(mut self, value: Arc<dyn TopologyRendererPort>) -> Self {
        self.topology_renderer = Some(value);
        self
    }

    /// Resolves the topology/inventory renderer port.
    pub fn topology_renderer(&self) -> Result<Arc<dyn TopologyRendererPort>, NodError> {
        self.topology_renderer
            .clone()
            .ok_or_else(|| NodError::missing_binding("TopologyRendererPort"))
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

    /// Registers the daemon runtime-instance lock adapter.
    pub fn with_runtime_lock(mut self, value: Arc<dyn RuntimeLockPort>) -> Self {
        self.runtime_lock = Some(value);
        self
    }

    /// Resolves the runtime-instance lock adapter, or raises a config error when missing.
    pub fn runtime_lock(&self) -> Result<Arc<dyn RuntimeLockPort>, NodError> {
        self.runtime_lock
            .clone()
            .ok_or_else(|| NodError::missing_binding("RuntimeLockPort"))
    }

    /// Registers the provider declaration adapter.
    pub fn with_integration_declarations(
        mut self,
        value: Arc<dyn IntegrationDeclarationPort>,
    ) -> Self {
        self.integration_declarations = Some(value);
        self
    }

    /// Optional provider declaration adapter accessor.
    pub fn integration_declarations_opt(&self) -> Option<Arc<dyn IntegrationDeclarationPort>> {
        self.integration_declarations.clone()
    }

    /// Resolves the provider declaration adapter, or raises a config error when missing.
    pub fn integration_declarations(
        &self,
    ) -> Result<Arc<dyn IntegrationDeclarationPort>, NodError> {
        self.integration_declarations
            .clone()
            .ok_or_else(|| NodError::missing_binding("IntegrationDeclarationPort"))
    }

    /// Registers the provider state adapter.
    pub fn with_integration_state(mut self, value: Arc<dyn IntegrationStatePort>) -> Self {
        self.integration_state = Some(value);
        self
    }

    /// Resolves the provider state adapter, or raises a config error when missing.
    pub fn integration_state(&self) -> Result<Arc<dyn IntegrationStatePort>, NodError> {
        self.integration_state
            .clone()
            .ok_or_else(|| NodError::missing_binding("IntegrationStatePort"))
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
        self.coordinator_snapshot_store.clone()
    }

    /// The bound approval store, when one was configured.
    pub fn approvals(&self) -> Option<Arc<dyn ApprovalStorePort>> {
        self.approvals.clone()
    }

    /// Binds the GitOps build pool configuration used for direct build paths.
    pub fn with_build_config(mut self, config: GitOpsBuildConfig) -> Self {
        self.build_config = Some(config);
        self
    }

    /// Effective build pool configuration (defaults when unbound).
    pub fn build_config(&self) -> GitOpsBuildConfig {
        self.build_config.clone().unwrap_or_default()
    }

    /// Binds the loaded node configuration for trust/authority/plan metadata.
    pub fn with_node_config(mut self, config: NodeConfig) -> Self {
        self.node_config = Some(config);
        self
    }

    /// The bound node configuration, when one was loaded.
    pub fn node_config(&self) -> Option<&NodeConfig> {
        self.node_config.as_ref()
    }

    /// Binds the shared build campaign state store.
    pub fn with_build_state_store(mut self, store: Arc<dyn BuildCampaignStatePort>) -> Self {
        self.build_state_store = Some(store);
        self
    }

    /// Resolves the bound build campaign state store.
    pub fn build_state_store(&self) -> Option<Arc<dyn BuildCampaignStatePort>> {
        self.build_state_store.clone()
    }

    /// Binds the per-campaign shared lock adapter.
    pub fn with_build_lock(mut self, lock: Arc<dyn BuildCampaignLockPort>) -> Self {
        self.build_lock = Some(lock);
        self
    }

    /// Resolves the bound build campaign lock adapter.
    pub fn build_lock(&self) -> Option<Arc<dyn BuildCampaignLockPort>> {
        self.build_lock.clone()
    }

    /// Binds the build artifact/GC-root transfer adapter.
    pub fn with_build_artifacts(mut self, artifacts: Arc<dyn BuildContentTransferPort>) -> Self {
        self.build_artifacts = Some(artifacts);
        self
    }

    /// Resolves the bound build artifact transfer adapter.
    pub fn build_artifacts(&self) -> Option<Arc<dyn BuildContentTransferPort>> {
        self.build_artifacts.clone()
    }

    /// Binds the signed build message transport adapter.
    pub fn with_build_transport(mut self, transport: Arc<dyn BuildTransportPort>) -> Self {
        self.build_transport = Some(transport);
        self
    }

    /// Resolves the bound build transport adapter.
    pub fn build_transport(&self) -> Option<Arc<dyn BuildTransportPort>> {
        self.build_transport.clone()
    }

    /// Binds the build adapter registry.
    pub fn with_build_registry(mut self, registry: Arc<dyn BuildAdapterRegistryPort>) -> Self {
        self.build_registry = Some(registry);
        self
    }

    /// Resolves the bound build adapter registry.
    pub fn build_registry(&self) -> Option<Arc<dyn BuildAdapterRegistryPort>> {
        self.build_registry.clone()
    }

    /// Binds the shared daemon-level build campaign coordinator so protocol
    /// handlers and GitOps campaign runners share one coordinator runtime.
    pub fn with_build_coordinator(
        mut self,
        coordinator: Arc<crate::build_campaign::BuildCampaignCoordinator>,
    ) -> Self {
        self.build_coordinator = Some(coordinator);
        self
    }

    /// Resolves the shared build campaign coordinator, when bound.
    pub fn build_coordinator(
        &self,
    ) -> Option<Arc<crate::build_campaign::BuildCampaignCoordinator>> {
        self.build_coordinator.clone()
    }

    /// Binds the node identity keypair for signed build messages/campaigns.
    pub fn with_node_keypair(mut self, keypair: Arc<nod_domain::identity::NodeKeypair>) -> Self {
        self.node_keypair = Some(keypair);
        self
    }

    /// Resolves the bound node identity keypair.
    pub fn node_keypair(&self) -> Option<Arc<nod_domain::identity::NodeKeypair>> {
        self.node_keypair.clone()
    }

    /// Binds the graceful shutdown hook for process-owned infrastructure.
    pub fn with_shutdown(mut self, port: Arc<dyn ShutdownPort>) -> Self {
        self.shutdown = Some(port);
        self
    }

    /// Gracefully releases process-owned resources bound to this context (for
    /// example a lazy outbound Iroh client endpoint). No-op when no shutdown
    /// hook is bound. Implementations are idempotent.
    pub async fn shutdown(&self) {
        if let Some(port) = &self.shutdown {
            port.shutdown().await;
        }
    }

    /// Binds the enabled feature set loaded from `.nod.toml`.
    pub fn with_features(mut self, features: crate::config_layer::FeatureSet) -> Self {
        self.features = features;
        self
    }

    /// The enabled feature set (defaults to none).
    pub fn features(&self) -> crate::config_layer::FeatureSet {
        self.features
    }

    /// Binds the configuration-layer service (CFG-2).
    pub fn with_config_layer(
        mut self,
        service: Arc<crate::config_layer::ConfigLayerService>,
    ) -> Self {
        self.config_layer = Some(service);
        self
    }

    /// Resolves the configuration-layer service when bound.
    pub fn config_layer(&self) -> Option<Arc<crate::config_layer::ConfigLayerService>> {
        self.config_layer.clone()
    }

    /// Binds the `[config_layer] apply_gate` setting (CFG-4c E14).
    pub fn with_config_apply_gate(
        mut self,
        apply_gate: nod_domain::config_layer::ConfigApplyGate,
    ) -> Self {
        self.config_apply_gate = apply_gate;
        self
    }

    /// The configured apply-gate setting (default off).
    pub fn config_apply_gate(&self) -> nod_domain::config_layer::ConfigApplyGate {
        self.config_apply_gate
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

    /// Binds the local capability executor.
    pub fn with_capability_executor(mut self, executor: Arc<dyn CapabilityExecutorPort>) -> Self {
        self.capability_executor = Some(executor);
        self
    }

    /// The local capability executor, when bound.
    pub fn capability_executor(&self) -> Option<Arc<dyn CapabilityExecutorPort>> {
        self.capability_executor.clone()
    }

    /// Binds the capability execution router.
    pub fn with_execution_router(mut self, router: Arc<ExecutionRouter>) -> Self {
        self.execution_router = Some(router);
        self
    }

    /// The capability execution router, when bound.
    pub fn execution_router(&self) -> Option<Arc<ExecutionRouter>> {
        self.execution_router.clone()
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

    /// Binds the core store-path distribution service.
    pub fn with_store_path_service(mut self, service: Arc<StoreDistributionService>) -> Self {
        self.store_path_service = Some(service);
        self
    }

    /// Resolves the bound core store-path distribution service.
    pub fn store_path_service(&self) -> Result<Arc<StoreDistributionService>, NodError> {
        self.store_path_service
            .clone()
            .ok_or_else(|| NodError::missing_binding("StoreDistributionService"))
    }

    /// The bound core store-path distribution service, when present.
    pub fn store_path_service_opt(&self) -> Option<Arc<StoreDistributionService>> {
        self.store_path_service.clone()
    }

    /// Binds the local cache engine service.
    pub fn with_cache_service(mut self, service: Arc<CacheService>) -> Self {
        self.cache_service = Some(service);
        self
    }

    /// Resolves the local cache engine service.
    pub fn cache_service(&self) -> Result<Arc<CacheService>, NodError> {
        self.cache_service
            .clone()
            .ok_or_else(|| NodError::missing_binding("CacheService"))
    }

    /// The local cache engine service, when bound.
    pub fn cache_service_opt(&self) -> Option<Arc<CacheService>> {
        self.cache_service.clone()
    }

    /// Binds the peer cache serving/fetch service.
    pub fn with_cache_peer_service(mut self, service: Arc<CachePeerService>) -> Self {
        self.cache_peer_service = Some(service);
        self
    }

    /// Resolves the bound peer cache service.
    pub fn cache_peer_service(&self) -> Result<Arc<CachePeerService>, NodError> {
        self.cache_peer_service
            .clone()
            .ok_or_else(|| NodError::config("cache peer service is not configured"))
    }

    /// The bound peer cache service, when present.
    pub fn cache_peer_service_opt(&self) -> Option<Arc<CachePeerService>> {
        self.cache_peer_service.clone()
    }

    /// Binds the default cache namespace for operations that omit one.
    pub fn with_cache_namespace(mut self, namespace: CacheNamespace) -> Self {
        self.cache_namespace = Some(namespace);
        self
    }

    /// Binds the running cache HTTP listener address for status reporting.
    pub fn with_cache_http_listen(mut self, listen: Option<String>) -> Self {
        self.cache_http_listen = listen;
        self
    }

    /// Configured/running cache HTTP listener address, when bound.
    pub fn cache_http_listen(&self) -> Option<String> {
        self.cache_http_listen.clone()
    }

    /// Resolves an explicit namespace or the bound default (falling back to
    /// `default` when no runtime namespace was bound).
    pub fn resolve_cache_namespace(
        &self,
        explicit: Option<&str>,
    ) -> Result<CacheNamespace, NodError> {
        match explicit {
            Some(value) => CacheNamespace::parse(value)
                .map_err(|error| NodError::config(format!("cache.namespace: {error}"))),
            None => Ok(self
                .cache_namespace
                .clone()
                .unwrap_or_else(CacheNamespace::default_namespace)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::config::{FleetDefaults, HostOverrides};
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::BuilderHost;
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
            async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;
        }
    }

    mock! {
        FakeConfigStore {}
        #[async_trait]
        impl ConfigStorePort for FakeConfigStore {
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
        let (eval, local, remote) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote));
        let local = HostEntity::new("jello", "jello-machine", true);
        let remote = HostEntity::new("atlas", "10.0.0.8", false);
        let local_d = ctx.deployer_for(&local);
        let remote_d = ctx.deployer_for(&remote);
        assert!(
            !Arc::ptr_eq(&local_d, &remote_d),
            "local and remote deployers must be distinct bindings"
        );
    }

    #[test]
    fn unknown_service_is_a_config_error() {
        let (eval, local, remote) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote));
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
    async fn local_host_probes_through_local_deployer() {
        let mut local = MockFakeDeployer::new();
        local
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(true));
        let (eval, _, remote) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote));
        let host = HostEntity::new("jello", "jello-machine", true);
        let is_up = ctx
            .deployer_for(&host)
            .check_reachability(&host)
            .await
            .unwrap();
        assert!(is_up, "local deployer probes reachability");
    }

    #[tokio::test]
    async fn optional_services_register_and_dispatch_to_their_mocks() {
        let config = MockFakeConfigStore::new();

        let mut health = MockFakeHealthChecker::new();
        health
            .expect_verify_health()
            .times(1)
            .returning(move |_| Ok(true));

        let mut audit = MockFakeAuditStore::new();
        audit.expect_record().times(1).returning(move |_| Ok(()));

        let (eval, local, remote) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote))
            .with_config_store(Arc::new(config))
            .with_health_checker(Arc::new(health))
            .with_audit_store(Arc::new(audit));

        let host = HostEntity::new("atlas", "10.0.0.8", false);
        assert!(ctx.config_store().is_ok());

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
                nod_domain::audit::AuditOperation::deploy(),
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

    struct RecordingShutdownPort {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ShutdownPort for RecordingShutdownPort {
        async fn shutdown(&self) {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn shutdown_delegates_to_the_bound_port_and_is_a_noop_when_unbound() {
        let (eval, local, remote) = dependencies();
        let bare = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote));
        bare.shutdown().await;

        let port = Arc::new(RecordingShutdownPort {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (eval, local, remote) = dependencies();
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote))
            .with_shutdown(port.clone());
        ctx.shutdown().await;
        assert_eq!(port.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn event_sink_is_optional_and_bindable() {
        let (eval, local, remote) = dependencies();
        let bare = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote));
        assert!(bare.event_sink().is_none());

        let (eval, local, remote) = dependencies();
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote))
            .with_event_sink(sink.clone());
        let bound = ctx.event_sink().expect("sink is bound");
        bound.emit(nod_domain::event::Event::DaemonPaused {});
        assert_eq!(sink.events.lock().unwrap().len(), 1);
    }
}
