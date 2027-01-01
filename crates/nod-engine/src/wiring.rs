//! Presentation-layer composition root (ADR-008).
//!
//! `main` is the only place concrete adapters are wired into the port-holding
//! [`AppContext`]. The application layer (context.rs) holds only the container
//! over `dyn Trait` ports and never imports concrete adapters (ADR-001); this
//! module owns that concrete construction and is invoked from each command arm
//! in `main.rs`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use nod_application::artifacts::ArtifactService;
use nod_application::build::InMemoryBuildAdapterRegistry;
use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::contract::ApiError;
use nod_application::execution::ExecutionRouter;
use nod_application::operations::OperationsContext;
use nod_application::remote_security::RemoteSecurityService;
use nod_application::store_path::StoreDistributionService;
use nod_domain::actor::Actor;
use nod_domain::config_layer::{EvalLimits, RedactionRules};
use nod_domain::control::ResolvedDaemonTarget;
use nod_domain::errors::NodError;
use nod_domain::governance::PolicySet;
use nod_domain::identity::{NodeKeypair, TrustState};
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::build::{BuildAdapterRegistryPort, BuildContentTransferPort};
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::policy_loader::PolicyLoaderPort;
use nod_domain::ports::shutdown::ShutdownPort;
use nod_domain::ports::store::StorePort;
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_domain::ports::transport::TransportPort;
use nod_domain::trust::Principal;
use nod_infrastructure::artifacts::{RuntimeArtifacts, ARTIFACT_BLOBS_ALPN};
use nod_infrastructure::boot_loader::LocalBootLoader;
use nod_infrastructure::build::LocalNixStoreAdapter;
use nod_infrastructure::build::{
    build_artifacts_root, FileBuildCampaignLock, JsonBuildCampaignStore,
    LocalBuildArtifactTransfer, NixAdapterConfig, NixBuildAdapter, NodeProtocolBuildTransport,
    RemoteBuildArtifactTransfer,
};
use nod_infrastructure::capabilities::detect_runtime_environment;
use nod_infrastructure::config::integration_declarations::FleetIntegrationDeclarations;
use nod_infrastructure::config::policy::FilePolicyLoader;
pub use nod_infrastructure::config::runtime::default_state_dir;
use nod_infrastructure::config::toml_config::TomlConfigStore;
use nod_infrastructure::config_layer::{
    AtermDerivationGraph, GitEvidenceStore, GitIntentRepo, GitSourceFetch, InMemoryEvalCache,
    NixCliEvaluation, NixOsSurfaceAdapter,
};
use nod_infrastructure::control::{agent_token_from_env, local_daemon_socket, DaemonClient};
use nod_infrastructure::crypto::generate_node_keypair;
use nod_infrastructure::deployment::local_deployer::LocalDeployer;
use nod_infrastructure::execution::LocalCapabilityHandler;
use nod_infrastructure::git::CliGit;
use nod_infrastructure::identity;
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::input_files::LocalInputFiles;
use nod_infrastructure::nix::cli_evaluator::NixCliEvaluator;
use nod_infrastructure::nix::cli_flake::NixCliFlakeStore;
use nod_infrastructure::nix::closure_diff::CliClosureDiff;
use nod_infrastructure::node_protocol::IrohRemoteNodePort;
use nod_infrastructure::node_protocol::NodeProtocolServer;
use nod_infrastructure::process_runner::OsProcessRunner;
use nod_infrastructure::provider::process::ProcessProviderFactory;
use nod_infrastructure::provision::LocalIsoBuilder;
use nod_infrastructure::secret::PluggableSecretStore;
use nod_infrastructure::state::{
    DaemonApprovalStore, DaemonAuditStore, FileCoordinatorSnapshotStore, JsonGitOpsRolloutStore,
    LocalAuditStore, PrivateApprovalStore, PrivateAuthorityStore, PrivateBootAssessmentStore,
    PrivateLocalRollbackStore, PrivatePlatformPolicyStore, PrivatePullPermitStore,
    PrivateReleaseAuthorizationStore, ReleaseAuthorizationDirectory,
};
use nod_infrastructure::state::{FileRuntimeLock, FileSyncLock, JsonSyncStateStore, SyncLock};
use nod_infrastructure::storage::integration_state::FileIntegrationState;
use nod_infrastructure::store_path::runtime::RuntimeStorePath;
use nod_infrastructure::store_path::server::StorePathServeRouter;
use nod_infrastructure::system::OsSystemPort;
use nod_infrastructure::topology_render::TopologyRendererRegistry;
use nod_infrastructure::transport::{bind_standalone_serving_transport, IrohTransport};

/// Loads the node configuration for embedded/CLI execution: explicit
/// `NOD_NODE_CONFIG`, else `/etc/nod/node.toml` when present, else defaults.
pub fn load_node_config(explicit: Option<&Path>) -> Result<NodeConfig, NodError> {
    if let Some(path) = explicit {
        return nod_infrastructure::config::node_config::load(path);
    }
    if let Some(path) = std::env::var_os("NOD_NODE_CONFIG").filter(|value| !value.is_empty()) {
        return nod_infrastructure::config::node_config::load(Path::new(&path));
    }
    let default_path = Path::new("/etc/nod/node.toml");
    if default_path.is_file() {
        return nod_infrastructure::config::node_config::load(default_path);
    }
    Ok(NodeConfig::default())
}

/// Loads the feature set from the repository `.nod.toml` (off by default).
pub fn load_feature_set(flake_path: &Path) -> Result<FeatureSet, NodError> {
    let store = TomlConfigStore::new(flake_path)?;
    Ok(FeatureSet::from_config_layer(store.config_layer().enabled))
}

/// Artifact runtime started for one-shot CLI commands that build or
/// distribute closures. Kept alive for the duration of the command.
pub struct CliArtifactRuntime {
    artifacts: Option<RuntimeArtifacts>,
    store_path: Option<RuntimeStorePath>,
    protocol_server: Option<NodeProtocolServer>,
    iroh: Option<Arc<IrohTransport>>,
}

impl CliArtifactRuntime {
    /// The running artifact service (present when `[artifacts]` is enabled).
    pub fn service(&self) -> Arc<ArtifactService> {
        self.artifacts
            .as_ref()
            .expect("artifact runtime was not started")
            .service()
    }

    /// The running core store-path distribution service, when started.
    pub fn store_path_service(&self) -> Option<Arc<StoreDistributionService>> {
        self.store_path.as_ref().map(RuntimeStorePath::service)
    }

    /// Stops the artifact/store data planes and closes the standalone endpoint.
    pub async fn shutdown(self) {
        if let Some(server) = self.protocol_server {
            server.shutdown().await;
        }
        if let Some(store_path) = self.store_path {
            store_path.shutdown().await;
        }
        if let Some(iroh) = &self.iroh {
            let _ = iroh.close().await;
        }
        if let Some(artifacts) = self.artifacts {
            artifacts.shutdown().await;
        }
    }
}

/// Core store-path runtime started for one-shot CLI/MCP store commands. Kept
/// alive for the duration of the command; independent of `[cache]`/`[artifacts]`.
pub struct CliStorePathRuntime {
    runtime: RuntimeStorePath,
    iroh: Option<Arc<IrohTransport>>,
}

impl CliStorePathRuntime {
    /// The running core store-path distribution service.
    pub fn service(&self) -> Arc<nod_application::store_path::StoreDistributionService> {
        self.runtime.service()
    }

    /// Stops the runtime and closes the standalone endpoint, if any.
    pub async fn shutdown(self) {
        self.runtime.shutdown().await;
        if let Some(iroh) = &self.iroh {
            let _ = iroh.close().await;
        }
    }
}

/// Starts the core store-path runtime for a one-shot CLI/MCP command using the
/// strict node configuration. When `require_iroh` is true a standalone
/// `nod-node/1` endpoint is bound (no new ALPN/listener) and attached.
pub async fn start_store_path_runtime(
    config: &NodeConfig,
    require_iroh: bool,
) -> Result<CliStorePathRuntime, NodError> {
    config.validate()?;
    let keypair =
        nod_infrastructure::identity_store::load_or_generate_node_identity(config)?.map(Arc::new);
    let use_iroh = require_iroh || config.transport.iroh.enabled;
    if require_iroh && !config.transport.iroh.enabled {
        return Err(NodError::config(
            "store pull requires [transport.iroh] enabled = true",
        ));
    }
    let iroh = if use_iroh {
        let keypair = keypair.clone().ok_or_else(|| {
            NodError::config(
                "store-path Iroh transfer requires a node identity key (configure identity.key_path)",
            )
        })?;
        Some(
            bind_standalone_serving_transport(config, &keypair, &[])
                .await
                .map_err(|error| {
                    NodError::config(format!("cannot start Iroh endpoint: {error}"))
                })?,
        )
    } else {
        None
    };
    let runtime = RuntimeStorePath::start(config, keypair, iroh.as_ref(), None).await?;
    Ok(CliStorePathRuntime { runtime, iroh })
}

/// Composition root: binds the real local providers, the Iroh node-peer
/// router and the node's local capability handler into [`AppContext`].
pub fn production(flake_path: &Path) -> Result<AppContext, NodError> {
    production_with_governance(flake_path, None, None)
}

fn production_with_governance(
    flake_path: &Path,
    governance: Option<&Governance>,
    node_config_path: Option<&Path>,
) -> Result<AppContext, NodError> {
    let node_config = load_node_config(node_config_path)?;
    let keypair = Arc::new(
        nod_infrastructure::identity_store::load_node_identity_for_cli(&node_config)?
            .unwrap_or(generate_node_keypair()?),
    );
    production_with_config(
        flake_path,
        governance,
        &node_config,
        keypair,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn production_with_config(
    flake_path: &Path,
    governance: Option<&Governance>,
    node_config: &NodeConfig,
    keypair: Arc<NodeKeypair>,
    artifact_service: Option<Arc<ArtifactService>>,
    store_path_service: Option<Arc<StoreDistributionService>>,
    iroh_transport: Option<Arc<IrohTransport>>,
) -> Result<AppContext, NodError> {
    let mut node_config = node_config.clone();
    if node_config.identity.node_id.is_none() {
        node_config.identity.node_id = Some(keypair.node_id().to_hex());
    }
    let node_config = &node_config;
    let evaluator = Arc::new(NixCliEvaluator::new());
    let local = Arc::new(LocalDeployer::new());
    let local_deployer: Arc<dyn DeployerPort> = local.clone();
    let local_store: Arc<dyn StorePort> = local.clone();
    let config_store = Arc::new(TomlConfigStore::new(flake_path)?);
    let config_layer_settings = config_store.config_layer();
    let secret_globs = config_store
        .secret_backends()
        .map(|backends| {
            backends
                .into_iter()
                .flat_map(|backend| backend.secret_globs)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let state_dir = governance
        .map(|governance| governance.state_dir.clone())
        .unwrap_or_else(default_state_dir);
    let rollout_store = Arc::new(JsonGitOpsRolloutStore::new(&state_dir));
    let pull_permit_store = Arc::new(PrivatePullPermitStore::new(&state_dir));
    let release_authorization_store = Arc::new(PrivateReleaseAuthorizationStore::new(&state_dir));
    let local_rollback_store = Arc::new(PrivateLocalRollbackStore::new(&state_dir));
    let boot_assessment_store = Arc::new(PrivateBootAssessmentStore::new(&state_dir));
    let release_authorization_directory = node_config
        .gitops
        .as_ref()
        .and_then(|gitops| gitops.release_authorizations_dir.as_ref())
        .map(|dir| {
            Arc::new(ReleaseAuthorizationDirectory::new(dir))
                as Arc<
                    dyn nod_domain::ports::release_authorization::ReleaseAuthorizationDirectoryPort,
                >
        });
    let coordinator_snapshot_store: Arc<
        dyn nod_domain::ports::coordinator::CoordinatorSnapshotStorePort,
    > = Arc::new(FileCoordinatorSnapshotStore::new(&state_dir));
    let audit_store = governance
        .and_then(|governance| governance.audit_store.clone())
        .unwrap_or_else(|| {
            default_audit_store(
                governance.and_then(|governance| governance.policy.as_ref()),
                &state_dir,
            )
        });
    let flake_port = Arc::new(NixCliFlakeStore::new());
    let secret_port = Arc::new(PluggableSecretStore::new());
    let iso_builder = Arc::new(LocalIsoBuilder::new());
    let topology_renderer = Arc::new(TopologyRendererRegistry::new());
    let closure_diff = Arc::new(CliClosureDiff::new());
    let sync_lock = Arc::new(FileSyncLock::new());
    let runtime_lock = Arc::new(FileRuntimeLock::new());
    let integration_declarations = Arc::new(FleetIntegrationDeclarations::new());
    let integration_state = Arc::new(FileIntegrationState::new());
    let provider_factory = Arc::new(ProcessProviderFactory::new());
    let process_runner = Arc::new(OsProcessRunner);
    let input_files = Arc::new(LocalInputFiles);
    let system = Arc::new(OsSystemPort);
    let actor = identity::current_actor();
    let service_audit_store = audit_store.clone();
    let service_keypair = keypair.clone();
    let mut inner = AppContext::new(
        evaluator.clone(),
        local_deployer.clone(),
        local_deployer.clone(),
    )
    .with_actor(actor.clone())
    .with_config_store(config_store.clone())
    .with_audit_store(audit_store.clone())
    .with_flake_port(flake_port.clone())
    .with_secret_port(secret_port.clone())
    .with_iso_builder(iso_builder.clone())
    .with_topology_renderer(topology_renderer.clone())
    .with_stores(local_store.clone(), local_store.clone())
    .with_closure_diff(closure_diff.clone())
    .with_sync_lock(sync_lock.clone())
    .with_runtime_lock(runtime_lock.clone())
    .with_integration_declarations(integration_declarations.clone())
    .with_integration_state(integration_state.clone())
    .with_provider_factory(provider_factory.clone())
    .with_process_runner(process_runner.clone())
    .with_input_files(input_files.clone())
    .with_system(system.clone())
    .with_state_dir(state_dir.clone())
    .with_gitops_rollout(rollout_store.clone())
    .with_pull_permit_state(pull_permit_store.clone())
    .with_release_authorization_state(release_authorization_store.clone())
    .with_local_rollback_state(local_rollback_store.clone())
    .with_boot_assessment_state(boot_assessment_store.clone())
    .with_boot_loader(Arc::new(LocalBootLoader::new()))
    .with_coordinator_snapshot_store(Some(coordinator_snapshot_store.clone()));
    if let Some(directory) = &release_authorization_directory {
        inner = inner.with_release_authorization_directory(directory.clone());
    }
    if let Some(service) = &artifact_service {
        inner = inner.with_artifact_service(service.clone());
    }
    if let Some(service) = &store_path_service {
        inner = inner.with_store_path_service(service.clone());
    }
    if let Some(governance) = governance {
        inner = governance.apply(inner);
    }

    let capability_registry =
        nod_infrastructure::capabilities::load_capability_registry(node_config)?;
    let environment = detect_runtime_environment(node_config);
    let mut descriptor = node_config.descriptor(
        env!("CARGO_PKG_VERSION"),
        vec!["nod-node/1".to_string()],
        &capability_registry,
        &environment,
    );
    descriptor.node_id = keypair.node_id().to_hex();
    let local_handler = Arc::new(
        LocalCapabilityHandler::new(
            Arc::new(inner),
            flake_path,
            state_dir.clone(),
            node_config.clone(),
            descriptor,
        )
        .with_enforce_capabilities(false)
        .with_enforce_policy(false)
        .with_journal(false),
    );
    let remote_client = match &iroh_transport {
        Some(iroh) => Arc::new(IrohRemoteNodePort::new_with_transport(
            node_config.clone(),
            keypair.clone(),
            iroh.clone(),
        )),
        None => Arc::new(IrohRemoteNodePort::new(
            node_config.clone(),
            keypair.clone(),
        )),
    };
    let shutdown_port: Arc<dyn ShutdownPort> = remote_client.clone();
    if iroh_transport.is_none() {
        if let Some(governance) = governance {
            governance.register_shutdown(shutdown_port.clone());
        }
    }
    let build_state_store = Arc::new(JsonBuildCampaignStore::new(&state_dir));
    let build_lock = Arc::new(FileBuildCampaignLock::new(&state_dir));
    let build_gc_roots = node_config
        .artifacts
        .resolved_cache_dir(&node_config.state)
        .join("gcroots");
    let nix_store = Arc::new(LocalNixStoreAdapter::new(
        node_config.store.nix_store_root.clone(),
        &build_gc_roots,
    ));
    let mut local_build_artifacts =
        LocalBuildArtifactTransfer::new(build_artifacts_root(&state_dir)).with_nix_store(nix_store);
    if let Some(service) = &store_path_service {
        local_build_artifacts = local_build_artifacts.with_store_distribution(service.clone());
    }
    let build_artifacts: Arc<dyn BuildContentTransferPort> = match &artifact_service {
        Some(service) => {
            let mut remote = RemoteBuildArtifactTransfer::new(local_build_artifacts)
                .with_artifacts(service.clone());
            if let Some(store) = &store_path_service {
                remote = remote.with_store_distribution(store.clone());
            }
            Arc::new(remote)
        }
        None => Arc::new(local_build_artifacts),
    };
    let build_transport = Arc::new(NodeProtocolBuildTransport::new(
        remote_client.clone(),
        node_config,
    )?);
    let build_registry = InMemoryBuildAdapterRegistry::new();
    for adapter_id in &node_config.build.adapters {
        if adapter_id.as_str() == nod_infrastructure::build::NIX_ADAPTER_ID {
            let mut nix_config = NixAdapterConfig::new(build_gc_roots.clone())
                .with_store_root(node_config.store.nix_store_root.clone());
            let mut adapter = NixBuildAdapter::new(nix_config.clone());
            if let Some(service) = &store_path_service {
                let distribution: Arc<dyn StorePathDistributionPort> = service.clone();
                adapter = adapter.with_execution(distribution, keypair.clone());
            }
            build_registry
                .register(Arc::new(adapter))
                .map_err(|error| {
                    NodError::config(format!("build adapter registration: {error}"))
                })?;
            let _ = &mut nix_config;
        }
    }
    let build_registry: Arc<dyn nod_domain::ports::build::BuildAdapterRegistryPort> =
        Arc::new(build_registry);
    let mut router_builder = ExecutionRouter::new(local_handler.clone(), remote_client)
        .with_actor_chain(vec![Principal::from_actor(&actor)])
        .with_local_node_config(node_config.clone())
        .with_node_keypair(keypair.clone());
    if let Some(service) = &store_path_service {
        let distribution: Arc<dyn StorePathDistributionPort> = service.clone();
        router_builder = router_builder.with_store_distribution(distribution);
    }
    let router = Arc::new(router_builder);
    let remote_deployer: Arc<dyn DeployerPort> = router.clone();
    let remote_store: Arc<dyn StorePort> = router.clone();

    let mut ctx = AppContext::new(evaluator, local_deployer, remote_deployer)
        .with_actor(actor)
        .with_config_store(config_store)
        .with_audit_store(audit_store)
        .with_flake_port(flake_port)
        .with_secret_port(secret_port)
        .with_iso_builder(iso_builder)
        .with_topology_renderer(topology_renderer)
        .with_stores(local_store, remote_store)
        .with_closure_diff(closure_diff)
        .with_sync_lock(sync_lock)
        .with_runtime_lock(runtime_lock)
        .with_integration_declarations(integration_declarations)
        .with_integration_state(integration_state)
        .with_provider_factory(provider_factory)
        .with_process_runner(process_runner)
        .with_input_files(input_files)
        .with_system(system)
        .with_state_dir(state_dir.clone())
        .with_gitops_rollout(rollout_store.clone())
        .with_pull_permit_state(pull_permit_store.clone())
        .with_release_authorization_state(release_authorization_store.clone())
        .with_local_rollback_state(local_rollback_store.clone())
        .with_boot_assessment_state(boot_assessment_store.clone())
        .with_boot_loader(Arc::new(LocalBootLoader::new()))
        .with_coordinator_snapshot_store(Some(coordinator_snapshot_store))
        .with_build_state_store(build_state_store)
        .with_build_lock(build_lock)
        .with_build_artifacts(build_artifacts)
        .with_build_transport(build_transport)
        .with_build_registry(build_registry)
        .with_node_keypair(keypair)
        .with_capability_executor(local_handler)
        .with_execution_router(router)
        .with_build_config(
            node_config
                .gitops
                .as_ref()
                .map(|gitops| gitops.build.clone())
                .unwrap_or_default(),
        )
        .with_node_config(node_config.clone())
        .with_shutdown(shutdown_port);
    if let Some(directory) = release_authorization_directory {
        ctx = ctx.with_release_authorization_directory(directory);
    }
    if let Some(service) = artifact_service {
        ctx = ctx.with_artifact_service(service);
    }
    if let Some(service) = store_path_service {
        ctx = ctx.with_store_path_service(service);
    }
    if let Some(coordinator) = node_config
        .coordinator
        .as_ref()
        .filter(|coordinator| coordinator.enrollment.enabled)
    {
        if !coordinator.enabled {
            return Err(NodError::config(
                "coordinator.enrollment.enabled requires coordinator.enabled = true",
            ));
        }
        let coordinator_id = coordinator.parsed_node_id()?.ok_or_else(|| {
            NodError::config("coordinator.enrollment.enabled requires coordinator.node_id")
        })?;
        if coordinator_id != service_keypair.node_id() {
            return Err(NodError::config(
                "coordinator.node_id must equal the coordinator node identity key",
            ));
        }
        let tenant = node_config
            .trust
            .tenant
            .clone()
            .ok_or_else(|| NodError::config("coordinator enrollment requires trust.tenant"))?;
        let trust_domain = node_config.trust.trust_domain.clone().ok_or_else(|| {
            NodError::config("coordinator enrollment requires trust.trust_domain")
        })?;
        let store = nod_infrastructure::state::FileEnrollmentRegistryStore::new(
            &state_dir,
            coordinator_id,
            tenant.clone(),
            trust_domain.clone(),
        );
        let events = ctx.event_sink();
        let service = nod_application::enrollment::EnrollmentService::new(
            service_keypair,
            coordinator.enrollment.clone(),
            tenant,
            trust_domain,
            Arc::new(store),
            Some(service_audit_store),
            events,
        )?;
        ctx = ctx.with_enrollment_service(Some(Arc::new(service)));
    }
    if let Some(governance) = governance {
        ctx = governance.apply(ctx);
    }
    let features = FeatureSet::from_config_layer(config_layer_settings.enabled);
    ctx = ctx
        .with_features(features)
        .with_config_apply_gate(config_layer_settings.apply_gate);
    if config_layer_settings.enabled {
        let limits = EvalLimits::default();
        let redaction = RedactionRules::new(secret_globs);
        let evaluation = Arc::new(NixCliEvaluation::new(
            limits.clone(),
            Some(redaction.clone()),
            config_layer_settings.intents_dir.clone(),
        ));
        let cache = Arc::new(InMemoryEvalCache::new());
        let surface: Arc<dyn SurfaceAdapterPort> =
            Arc::new(NixOsSurfaceAdapter::new(evaluation).with_cache(cache));
        let source_fetch = Arc::new(GitSourceFetch::new(
            config_layer_settings.intents_dir.clone(),
        ));
        let intent_repo = Arc::new(GitIntentRepo::new(
            config_layer_settings.intents_dir.clone(),
        ));
        let evidence_store = Arc::new(GitEvidenceStore::new());
        let service = Arc::new(
            ConfigLayerService::new(
                source_fetch,
                vec![surface],
                config_layer_settings.intents_dir.clone(),
                limits,
            )
            .with_intent_repo(intent_repo)
            .with_evidence_store(evidence_store)
            .with_derivation_graph(Arc::new(AtermDerivationGraph::new()))
            .with_redaction_rules(redaction),
        );
        ctx = ctx.with_config_layer(service);
    }
    Ok(ctx)
}

/// Governance state loaded once per process (actor, policy, approvals, state dir).
#[derive(Clone)]
pub struct Governance {
    /// Authenticated actor of this process.
    pub actor: Actor,
    /// Parsed governance policy, when one was configured.
    pub policy: Option<Arc<PolicySet>>,
    /// Approval store in the shared state directory.
    pub approvals: Option<Arc<dyn ApprovalStorePort>>,
    /// Daemon-first signed audit store with local private-store fallback.
    pub audit_store: Option<Arc<dyn AuditStorePort>>,
    /// Shared state directory for approvals and reconciler state.
    pub state_dir: std::path::PathBuf,
    /// Policy loader used to reload the system+local policy set.
    pub policy_loader: Option<Arc<dyn PolicyLoaderPort>>,
    /// Process-lifetime shutdown handles registered by one-shot CLI contexts
    /// (lazy outbound client endpoints). Shared runtime-owned endpoints are not
    /// registered; their runtimes close them.
    pub shutdown_handles: Arc<Mutex<Vec<Arc<dyn ShutdownPort>>>>,
}

impl Governance {
    /// Loads governance from the CLI/env policy path and `.nod.toml`
    /// `[defaults].policy`, resolving the current actor and approval store.
    ///
    /// CLI commands resolve config relative to the invocation cwd.
    pub fn load(cli_policy: Option<&Path>) -> Result<Self, NodError> {
        Self::load_from(cli_policy, Path::new("."))
    }

    /// Loads governance with `.nod.toml` discovery starting at `search_start`.
    ///
    /// `nod mcp --flake PATH` uses the resolved flake root here so a policy
    /// configured in the flake's `.nod.toml` is honoured and a foreign cwd
    /// config cannot affect (or break) MCP startup. Explicit `--policy` /
    /// `NOD_POLICY` still wins over `[defaults].policy`.
    pub fn load_from(cli_policy: Option<&Path>, search_start: &Path) -> Result<Self, NodError> {
        let loader: Arc<dyn PolicyLoaderPort> =
            Arc::new(FilePolicyLoader::new(cli_policy, search_start));
        let policy_set = loader.load()?;
        let policy = if policy_set.is_empty() {
            None
        } else {
            Some(Arc::new(policy_set))
        };
        let state_dir = default_state_dir();
        let approvals = default_approval_store(policy.as_ref(), &state_dir);
        let audit_store = default_audit_store(policy.as_ref(), &state_dir);
        Ok(Self {
            actor: identity::current_actor(),
            policy,
            approvals: Some(approvals),
            audit_store: Some(audit_store),
            state_dir,
            policy_loader: Some(loader),
            shutdown_handles: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Registers a process-owned handle to gracefully shut down when the
    /// one-shot CLI invocation finishes.
    pub fn register_shutdown(&self, handle: Arc<dyn ShutdownPort>) {
        match self.shutdown_handles.lock() {
            Ok(mut handles) => handles.push(handle),
            Err(poisoned) => poisoned.into_inner().push(handle),
        }
    }

    /// Gracefully shuts down every handle registered by contexts built through
    /// this governance. Drains the registry so repeated calls are no-ops.
    pub async fn shutdown(&self) {
        let handles: Vec<Arc<dyn ShutdownPort>> = match self.shutdown_handles.lock() {
            Ok(mut handles) => std::mem::take(&mut *handles),
            Err(poisoned) => poisoned.into_inner().drain(..).collect(),
        };
        for handle in handles {
            handle.shutdown().await;
        }
    }

    /// Returns a governance clone with a fresh shutdown collection scope.
    /// Long-lived adapters (MCP) use this per invocation so each call closes
    /// its own endpoints instead of accumulating handles in the CLI scope.
    pub fn with_fresh_shutdown_scope(&self) -> Self {
        let mut next = self.clone();
        next.shutdown_handles = Arc::new(Mutex::new(Vec::new()));
        next
    }

    /// Reloads the effective system+local policy set using the configured
    /// loader. Invalid policy fails closed and leaves the caller's copy intact.
    pub fn reload_policy(&self) -> Result<Self, NodError> {
        let Some(loader) = &self.policy_loader else {
            return Ok(self.clone());
        };
        let policy_set = loader.load()?;
        let mut next = self.clone();
        next.policy = if policy_set.is_empty() {
            None
        } else {
            Some(Arc::new(policy_set))
        };
        next.approvals = Some(default_approval_store(
            next.policy.as_ref(),
            &next.state_dir,
        ));
        next.audit_store = Some(default_audit_store(next.policy.as_ref(), &next.state_dir));
        Ok(next)
    }

    /// Returns governance rebound to an explicit state directory, rebuilding
    /// approval and audit stores against that directory.
    pub fn with_state_dir(&self, state_dir: std::path::PathBuf) -> Self {
        let mut next = self.clone();
        next.state_dir = state_dir.clone();
        next.approvals = Some(default_approval_store(next.policy.as_ref(), &state_dir));
        next.audit_store = Some(default_audit_store(next.policy.as_ref(), &state_dir));
        next
    }

    /// Applies this governance state to an application context.
    pub fn apply(&self, ctx: AppContext) -> AppContext {
        let mut ctx = ctx
            .with_actor(self.actor.clone())
            .with_policy(self.policy.clone())
            .with_approvals(self.approvals.clone())
            .with_state_dir(self.state_dir.clone());
        if let Some(audit_store) = &self.audit_store {
            ctx = ctx.with_audit_store(audit_store.clone());
        }
        ctx
    }

    /// Builds a dependency-free operations context carrying governance only.
    pub fn operations(&self, flake_path: &Path) -> OperationsContext {
        OperationsContext::bare(flake_path)
            .with_system(Arc::new(OsSystemPort))
            .with_actor(self.actor.clone())
            .with_policy(self.policy.clone())
            .with_approvals(self.approvals.clone())
            .with_coordinator_snapshot_store(Some(Arc::new(FileCoordinatorSnapshotStore::new(
                &self.state_dir,
            ))))
            .with_audit_store(self.audit_store.clone())
            .with_state_dir(self.state_dir.clone())
    }

    /// Builds the production graph with governance bound.
    pub fn production(&self, flake_path: &Path) -> Result<AppContext, NodError> {
        production_with_governance(flake_path, Some(self), None)
    }

    /// Builds the production graph with governance bound and an explicit node
    /// configuration path (the daemon's `--node-config`).
    pub fn production_with_node_config(
        &self,
        flake_path: &Path,
        node_config: Option<&Path>,
    ) -> Result<AppContext, NodError> {
        production_with_governance(flake_path, Some(self), node_config)
    }

    /// Builds the production graph with a running artifact runtime when the
    /// node config enables `[artifacts]`. One-shot CLI build/deploy/sync
    /// operations need it to export pinned sources/closures and pull builder
    /// artifacts.
    pub async fn production_with_node_config_and_artifacts(
        &self,
        flake_path: &Path,
        node_config_path: Option<&Path>,
    ) -> Result<(AppContext, Option<CliArtifactRuntime>), NodError> {
        let node_config = load_node_config(node_config_path)?;
        let keypair = Arc::new(
            nod_infrastructure::identity_store::load_node_identity_for_cli(&node_config)?
                .unwrap_or(generate_node_keypair()?),
        );
        let store_needed = node_config.store.serve.enabled
            || node_config.capabilities.enabled.iter().any(|capability| {
                capability.as_str() == nod_domain::capability::builtin::STORE_PULL
                    || capability.as_str() == nod_domain::capability::builtin::STORE_SERVE
            })
            || !node_config.build.adapters.is_empty();
        let artifacts_use_iroh =
            node_config.artifacts.enabled && node_config.transport.iroh.enabled;
        let store_use_iroh = store_needed && node_config.transport.iroh.enabled;
        let iroh = if artifacts_use_iroh || store_use_iroh {
            let mut additional_alpns = Vec::new();
            if node_config.artifacts.enabled {
                additional_alpns.push(ARTIFACT_BLOBS_ALPN.to_vec());
            }
            Some(
                bind_standalone_serving_transport(&node_config, &keypair, &additional_alpns)
                    .await
                    .map_err(|error| {
                        NodError::config(format!(
                            "cannot start standalone Iroh serving endpoint: {error}"
                        ))
                    })?,
            )
        } else {
            None
        };
        let mut artifacts = None;
        if node_config.artifacts.enabled {
            artifacts =
                Some(RuntimeArtifacts::start(&node_config, Some(&keypair), iroh.as_ref()).await?);
        }
        let mut store_path = None;
        if store_needed {
            store_path = Some(
                RuntimeStorePath::start(&node_config, Some(keypair.clone()), iroh.as_ref(), None)
                    .await?,
            );
        }
        let mut runtime = if artifacts.is_some() || store_path.is_some() {
            Some(CliArtifactRuntime {
                artifacts,
                store_path,
                protocol_server: None,
                iroh,
            })
        } else {
            None
        };
        let artifact_service = runtime
            .as_ref()
            .and_then(|runtime| runtime.artifacts.as_ref())
            .map(|artifacts| artifacts.service());
        let store_path_service = runtime
            .as_ref()
            .and_then(CliArtifactRuntime::store_path_service);
        let iroh_transport = runtime.as_ref().and_then(|runtime| runtime.iroh.clone());
        let server_keypair = keypair.clone();
        let ctx = production_with_config(
            flake_path,
            Some(self),
            &node_config,
            keypair,
            artifact_service,
            store_path_service.clone(),
            iroh_transport.clone(),
        )?;
        if node_config.store.serve.enabled {
            if let (Some(runtime), Some(service), Some(transport), Some(executor)) = (
                runtime.as_mut(),
                store_path_service,
                iroh_transport,
                ctx.capability_executor(),
            ) {
                let mut server_config = node_config.clone();
                server_config.identity.node_id = Some(server_keypair.node_id().to_hex());
                let state_dir = self.state_dir.clone();
                let identity_store = Arc::new(FileIdentityStateStore::for_state(&state_dir));
                let mut identity_state = identity_store.load()?;
                if identity_state.trust.anchors.is_empty() {
                    let anchors = server_config.peer_trust_anchors()?;
                    identity_state.trust = TrustState::new(
                        server_config.trust.tenant.clone(),
                        server_config.trust.trust_domain.clone(),
                        &anchors,
                    );
                    identity_store.save(&identity_state)?;
                }
                let remote_security = Arc::new(RemoteSecurityService::new(
                    identity_store,
                    Arc::new(PrivateAuthorityStore::new(&state_dir)),
                    Arc::new(PrivateApprovalStore::new(&state_dir)),
                    Arc::new(PrivatePlatformPolicyStore::new(&state_dir)),
                    None,
                    &server_config,
                )?);
                let security = RemoteSecurityService::protocol_context(
                    remote_security,
                    Arc::new(std::sync::RwLock::new(None)),
                    None,
                    None,
                );
                let descriptor = executor.descriptor();
                let store_port: Arc<dyn nod_domain::ports::store_path::StorePathServePort> =
                    service;
                let router = Arc::new(StorePathServeRouter::new(Some(store_port), None));
                let server = NodeProtocolServer::start_with_store_path(
                    transport,
                    server_config,
                    server_keypair,
                    descriptor,
                    executor,
                    security,
                    Some(router),
                )
                .await?;
                runtime.protocol_server = Some(server);
            }
        }
        Ok((ctx, runtime))
    }

    /// Builds the production graph with default node-config discovery and a
    /// running artifact runtime when configured.
    pub async fn production_with_artifacts(
        &self,
        flake_path: &Path,
    ) -> Result<(AppContext, Option<CliArtifactRuntime>), NodError> {
        self.production_with_node_config_and_artifacts(flake_path, None)
            .await
    }

    /// Replaces the bound actor (for example after resolving an agent token).
    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.actor = actor;
        self
    }
}

/// Builds the daemon-first approval backend. Embedded CLI fallback uses the
/// current private-store layout and only applies without a mandatory system
/// policy; legacy shared-file stores are never used.
fn default_approval_store(
    policy: Option<&Arc<PolicySet>>,
    state_dir: &Path,
) -> Arc<dyn ApprovalStorePort> {
    let has_system = policy.is_some_and(|policy| policy.has_system());
    let fallback: Option<Arc<dyn ApprovalStorePort>> = if has_system {
        None
    } else {
        Some(Arc::new(PrivateApprovalStore::new(state_dir)))
    };
    let client: Arc<dyn DaemonControlPort> = Arc::new(DaemonClient::from_env());
    Arc::new(DaemonApprovalStore::new(
        client,
        ResolvedDaemonTarget::Local {
            socket: local_daemon_socket(),
        },
        fallback,
    ))
}

/// Builds the daemon-first signed audit backend. Embedded CLI fallback uses
/// the current private signed-log layout and only applies without a mandatory
/// system policy; legacy per-user JSON stores are never used.
fn default_audit_store(
    policy: Option<&Arc<PolicySet>>,
    state_dir: &Path,
) -> Arc<dyn AuditStorePort> {
    let has_system = policy.is_some_and(|policy| policy.has_system());
    let fallback: Option<Arc<dyn AuditStorePort>> = if has_system {
        None
    } else {
        Some(Arc::new(LocalAuditStore::new(state_dir)))
    };
    let client: Arc<dyn DaemonControlPort> = Arc::new(DaemonClient::from_env());
    Arc::new(DaemonAuditStore::new(
        client,
        ResolvedDaemonTarget::Local {
            socket: local_daemon_socket(),
        },
        fallback,
        Some(state_dir.join("private").join("audit.jsonl")),
    ))
}

/// Maps an agent-token resolution failure to the public auth error contract.
pub fn map_agent_resolve_error(error: DaemonControlError) -> ApiError {
    match error {
        DaemonControlError::InvalidToken(detail) => ApiError::auth_invalid_token(detail),
        DaemonControlError::OwnerMismatch(detail) => ApiError::auth_owner_mismatch(detail),
        DaemonControlError::Unavailable(detail) => ApiError::auth_unavailable(format!(
            "cannot resolve NOD_AGENT_TOKEN via the local daemon: {detail}"
        )),
        other => ApiError::from(other),
    }
}

/// Resolves `NOD_AGENT_TOKEN` through the local daemon when it is set.
///
/// Without a token this returns the governance unchanged. With a token any
/// resolution failure is fail-closed so an invalid/revoked token or an
/// unavailable daemon cannot silently downgrade to the plain OS actor.
pub async fn resolve_agent_actor(mut governance: Governance) -> Result<Governance, ApiError> {
    if agent_token_from_env().is_none() {
        return Ok(governance);
    }
    let client = DaemonClient::from_env();
    let target = ResolvedDaemonTarget::Local {
        socket: local_daemon_socket(),
    };
    let actor = client
        .auth_resolve(&target)
        .await
        .map_err(map_agent_resolve_error)?;
    governance.actor = actor;
    Ok(governance)
}

/// Binds the reconciler ports on top of the production graph (ADR-028).
///
/// The state directory is per invocation because it comes from the resolved
/// sync options rather than from the flake; the composition root still owns
/// the concrete adapters.
pub fn with_sync(ctx: AppContext, state_dir: &Path) -> Result<AppContext, NodError> {
    let node_config = ctx.node_config().cloned().unwrap_or_default();
    let build_gc_roots = node_config
        .artifacts
        .resolved_cache_dir(&node_config.state)
        .join("gcroots");
    let nix_store = Arc::new(LocalNixStoreAdapter::new(
        node_config.store.nix_store_root.clone(),
        &build_gc_roots,
    ));
    let store_path_service = ctx.store_path_service_opt();
    let mut local_build_artifacts =
        LocalBuildArtifactTransfer::new(build_artifacts_root(state_dir)).with_nix_store(nix_store);
    if let Some(service) = &store_path_service {
        local_build_artifacts = local_build_artifacts.with_store_distribution(service.clone());
    }
    let build_artifacts: Arc<dyn BuildContentTransferPort> = match ctx.artifact_service_opt() {
        Some(service) => {
            let mut remote =
                RemoteBuildArtifactTransfer::new(local_build_artifacts).with_artifacts(service);
            if let Some(store) = &store_path_service {
                remote = remote.with_store_distribution(store.clone());
            }
            Arc::new(remote)
        }
        None => Arc::new(local_build_artifacts),
    };
    Ok(ctx
        .with_git_port(Arc::new(CliGit::new()))
        .with_state_dir(state_dir.to_path_buf())
        .with_gitops_rollout(Arc::new(JsonGitOpsRolloutStore::new(state_dir)))
        .with_pull_permit_state(Arc::new(PrivatePullPermitStore::new(state_dir)))
        .with_release_authorization_state(Arc::new(PrivateReleaseAuthorizationStore::new(
            state_dir,
        )))
        .with_local_rollback_state(Arc::new(PrivateLocalRollbackStore::new(state_dir)))
        .with_boot_assessment_state(Arc::new(PrivateBootAssessmentStore::new(state_dir)))
        .with_boot_loader(Arc::new(LocalBootLoader::new()))
        .with_sync_state(Arc::new(JsonSyncStateStore::new(state_dir)))
        .with_build_state_store(Arc::new(JsonBuildCampaignStore::new(state_dir)))
        .with_build_lock(Arc::new(FileBuildCampaignLock::new(state_dir)))
        .with_build_artifacts(build_artifacts))
}

/// Acquires the single-reconciler lock for `state_dir`.
pub fn sync_lock(state_dir: &Path) -> Result<SyncLock, NodError> {
    SyncLock::acquire(state_dir)
}

/// Whether a live reconciler currently holds the lock for `state_dir`.
pub fn sync_lock_held(state_dir: &Path) -> bool {
    SyncLock::held(state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_application::gitops_plan::{
        earlier_wave_store_sources, earlier_wave_store_sources_with_local_node,
    };
    use nod_application::pull::{PullPermitRuntime, PullPermitWorker};
    use nod_application::rollout::PullPermitDraft;
    use nod_domain::capability::NodeCapabilityId;
    use nod_domain::gitops::{
        GitOpsAuthority, GitOpsDistribution, GitOpsDistributionSource,
        GitOpsDistributionSourceKind, GitOpsPlan, GitOpsSource, GitOpsWaves,
        GITOPS_PLAN_SCHEMA_VERSION,
    };
    use nod_domain::governance::PolicyDocument;
    use nod_domain::health::{DeploymentReport, HealthVerdict};
    use nod_domain::host::HostEntity;
    use nod_domain::identity::IdentityState;
    use nod_domain::node_config::GitOpsPullAction;
    use nod_domain::permit::PullPermitExecutionStatus;
    use nod_domain::ports::capability_executor::{CapabilityExecutorPort, CapabilityRequest};
    use nod_domain::ports::identity::NodeKeyStorePort;
    use nod_domain::ports::pull_permit::PullPermitStatePort;
    use nod_infrastructure::capabilities::load_capability_registry;
    use nod_infrastructure::identity_store::{FileIdentityStateStore, FileNodeKeyStore};
    use nod_infrastructure::transport::IrohEndpointTicket;
    use std::path::PathBuf;
    use std::process::Command;

    fn test_governance(state_dir: &Path, allow: bool) -> Governance {
        let policy = allow.then(|| {
            Arc::new(PolicySet::from_document(
                PolicyDocument::from_toml_str("version = 1\ndefault = \"allow\"\n").unwrap(),
            ))
        });
        let audit_store: Arc<dyn AuditStorePort> = Arc::new(LocalAuditStore::new(state_dir));
        Governance {
            actor: identity::current_actor(),
            policy,
            approvals: None,
            audit_store: Some(audit_store),
            state_dir: state_dir.to_path_buf(),
            policy_loader: None,
            shutdown_handles: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn write_cli_node_config(temp: &Path, state_root: &Path, enable_iroh: bool) -> PathBuf {
        let transport = if enable_iroh {
            "[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = 0\n"
        } else {
            ""
        };
        let path = temp.join("node.toml");
        std::fs::write(
            &path,
            format!(
                "[state]\nroot = \"{}\"\n\n[capabilities]\nenabled = [\"store.serve\"]\n\n[store.serve]\nenabled = true\n\n{}",
                state_root.display(),
                transport
            ),
        )
        .unwrap();
        path
    }

    fn free_loopback_range(span: u16, excluded: u16) -> nod_domain::node_config::PortRange {
        for _ in 0..256 {
            let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let start = probe.local_addr().unwrap().port();
            drop(probe);
            let end = match start.checked_add(span - 1) {
                Some(end) => end,
                None => continue,
            };
            if excluded >= start && excluded <= end {
                continue;
            }
            let mut sockets = Vec::new();
            let mut free = true;
            for port in start..=end {
                match std::net::UdpSocket::bind(("127.0.0.1", port)) {
                    Ok(socket) => sockets.push(socket),
                    Err(_) => {
                        free = false;
                        break;
                    }
                }
            }
            drop(sockets);
            if free {
                return nod_domain::node_config::PortRange { start, end };
            }
        }
        panic!("could not allocate a free contiguous loopback UDP range");
    }

    async fn occupied_loopback_port(seed: u8) -> (Arc<IrohTransport>, u16) {
        let daemon_config = nod_domain::node_config::IrohTransportConfig {
            enabled: true,
            relay_mode: nod_domain::node_config::IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            ..Default::default()
        };
        let daemon =
            IrohTransport::bind(&daemon_config, &NodeKeypair::from_secret_bytes([seed; 32]))
                .await
                .unwrap();
        let port = daemon
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("daemon endpoint has a bound socket")
            .port();
        (daemon, port)
    }

    fn write_range_node_config(
        temp: &Path,
        state_root: &Path,
        occupied_port: u16,
        range: nod_domain::node_config::PortRange,
        artifacts: bool,
    ) -> PathBuf {
        let artifacts_section = if artifacts {
            "\n[artifacts]\nenabled = true\n"
        } else {
            ""
        };
        let path = temp.join("node-range.toml");
        std::fs::write(
            &path,
            format!(
                "[state]\nroot = \"{}\"\n\n[identity]\nkey_path = \"{}\"\n\n[capabilities]\nenabled = [\"store.serve\"]\n\n[store.serve]\nenabled = true\n\n[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = {occupied_port}\nstandalone_port_range = {{ start = {}, end = {} }}\n{}",
                state_root.display(),
                temp.join("node.key").display(),
                range.start,
                range.end,
                artifacts_section
            ),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn production_binds_the_execution_router_and_config_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".nod.toml"),
            "[hosts.atlas]\npeer_endpoint = \"nod-iroh:v1:ticket\"\nroles = [\"gpu-builder\"]\n",
        )
        .unwrap();
        let ctx = production(dir.path()).unwrap();
        assert!(ctx.execution_router().is_some());
        assert!(ctx.capability_executor().is_some());
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let overrides = ctx
            .config_store()
            .unwrap()
            .host_overrides("atlas")
            .await
            .unwrap();
        assert_eq!(
            overrides.peer_endpoint.as_deref(),
            Some("nod-iroh:v1:ticket")
        );
        assert_eq!(overrides.roles, Some(vec!["gpu-builder".to_string()]));
        let _ = host;
    }

    #[test]
    fn governance_load_from_uses_the_given_search_start() {
        let dir = tempfile::tempdir().unwrap();
        let flake = dir.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        std::fs::write(
            flake.join(".nod.toml"),
            "[defaults]\npolicy = \"policy.toml\"\n",
        )
        .unwrap();
        std::fs::write(
            flake.join("policy.toml"),
            "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"deny\"\nactors = [\"*\"]\ncapabilities = [\"audit_list\"]\neffect = \"deny\"\n",
        )
        .unwrap();

        let governance = Governance::load_from(None, &flake).unwrap();
        let policy = governance.policy.expect("policy from flake config");
        assert!(policy.approvers().is_empty());
        let local = policy.local.as_ref().expect("local policy layer");
        assert_eq!(local.rules.len(), 1);
        assert_eq!(local.rules[0].id, "deny");
    }
    struct RecordingShutdownPort {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ShutdownPort for RecordingShutdownPort {
        async fn shutdown(&self) {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn governance_shutdown_runs_registered_handles_once_across_clones() {
        let dir = tempfile::tempdir().unwrap();
        let governance = test_governance(dir.path(), true);
        let port = Arc::new(RecordingShutdownPort {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let clone = governance.clone();
        clone.register_shutdown(port.clone());

        governance.shutdown().await;
        assert_eq!(port.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        governance.shutdown().await;
        assert_eq!(
            port.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "shutdown registry must drain so later calls are no-ops"
        );
    }

    #[tokio::test]
    async fn production_registers_the_lazy_client_shutdown_handle() {
        let dir = tempfile::tempdir().unwrap();
        let flake = dir.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let state = dir.path().join("state");
        let config = write_cli_node_config(dir.path(), &state, false);
        let governance = test_governance(&state, true);
        let ctx = governance
            .production_with_node_config(&flake, Some(&config))
            .unwrap();
        assert_eq!(
            governance.shutdown_handles.lock().unwrap().len(),
            1,
            "lazy client endpoint must be registered for graceful CLI shutdown"
        );
        ctx.shutdown().await;
        governance.shutdown().await;
        assert!(governance.shutdown_handles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cli_local_store_serve_uses_bound_store_path_service() {
        let temp = tempfile::tempdir().unwrap();
        let flake = temp.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let state = temp.path().join("state");
        let config = write_cli_node_config(temp.path(), &state, false);
        let governance = test_governance(&state, true);
        let (ctx, runtime) = governance
            .production_with_node_config_and_artifacts(&flake, Some(&config))
            .await
            .unwrap();
        let missing = "/nix/store/00000000000000000000000000000000-nod-missing";
        let executor = ctx.capability_executor().unwrap();
        let request = CapabilityRequest::new(
            NodeCapabilityId::parse("store.serve").unwrap(),
            "target",
            serde_json::json!({ "roots": [missing] }),
        );
        let error = executor
            .execute_capability(request, None)
            .await
            .unwrap_err();
        assert!(
            !error
                .to_string()
                .contains("no binding registered for service 'StoreDistributionService'"),
            "local store.serve lost its StoreDistributionService binding: {error}"
        );
        assert!(
            error.to_string().contains("store.not_found")
                || error.to_string().contains("not found")
                || error.to_string().contains(missing),
            "expected a missing-path error, got: {error}"
        );
        if let Some(runtime) = runtime {
            runtime.shutdown().await;
        }
    }

    #[tokio::test]
    async fn cli_store_serving_fails_actionably_when_the_configured_port_is_occupied() {
        let temp = tempfile::tempdir().unwrap();
        let flake = temp.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let state = temp.path().join("state");
        let daemon_config = nod_domain::node_config::IrohTransportConfig {
            enabled: true,
            relay_mode: nod_domain::node_config::IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            ..Default::default()
        };
        let daemon = IrohTransport::bind(&daemon_config, &NodeKeypair::from_secret_bytes([41; 32]))
            .await
            .unwrap();
        let occupied_port = daemon
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("daemon endpoint has a bound socket")
            .port();
        let config = temp.path().join("node.toml");
        std::fs::write(
            &config,
            format!(
                "[state]\nroot = \"{}\"\n\n[identity]\nkey_path = \"{}\"\n\n[capabilities]\nenabled = [\"store.serve\"]\n\n[store.serve]\nenabled = true\n\n[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = {}\n",
                state.display(),
                temp.path().join("node.key").display(),
                occupied_port
            ),
        )
        .unwrap();
        let governance = test_governance(&state, false);
        let error = governance
            .production_with_node_config_and_artifacts(&flake, Some(&config))
            .await
            .err()
            .expect("serving runtime must fail when the configured port is occupied");
        assert!(matches!(error, NodError::Config { .. }), "got: {error:?}");
        let message = error.to_string();
        assert!(
            message.contains(&format!("127.0.0.1:{occupied_port}")),
            "got: {message}"
        );
        assert!(message.contains("already in use"), "got: {message}");
        assert!(message.contains("nod-daemon"), "got: {message}");
        assert!(
            message.contains("daemon control/rollout path"),
            "got: {message}"
        );
        assert!(
            message.contains("stop the conflicting process"),
            "got: {message}"
        );
        assert!(
            message.contains("transport.iroh.bind_addr/port"),
            "got: {message}"
        );

        // The standalone store-path runtime binds the same configured fixed
        // port for store CLI/MCP commands and must fail the same way.
        let node_config = load_node_config(Some(&config)).unwrap();
        let store_error = start_store_path_runtime(&node_config, true)
            .await
            .err()
            .expect("store-path runtime must fail when the configured port is occupied");
        assert!(
            matches!(store_error, NodError::Config { .. }),
            "got: {store_error:?}"
        );
        let store_message = store_error.to_string();
        assert!(
            store_message.contains(&format!("127.0.0.1:{occupied_port}")),
            "got: {store_message}"
        );
        assert!(store_message.contains("nod-daemon"), "got: {store_message}");

        daemon.close().await.unwrap();
    }

    #[tokio::test]
    async fn cli_store_serving_starts_a_protocol_server_on_its_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let flake = temp.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let state = temp.path().join("state");
        let config = write_cli_node_config(temp.path(), &state, true);
        let governance = test_governance(&state, false);
        let (_ctx, runtime) = governance
            .production_with_node_config_and_artifacts(&flake, Some(&config))
            .await
            .unwrap();
        assert!(
            governance.shutdown_handles.lock().unwrap().is_empty(),
            "runtime-owned shared endpoints must not be registered for client shutdown"
        );
        let runtime = runtime.expect("store serving runtime");
        assert!(runtime.iroh.is_some(), "CLI serving endpoint must be bound");
        assert!(
            runtime.protocol_server.is_some(),
            "CLI serving must mount a node-protocol store-path server"
        );
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn cli_serving_uses_standalone_range_shares_one_endpoint_and_closes_on_runtime_shutdown()
    {
        let temp = tempfile::tempdir().unwrap();
        let flake = temp.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let state = temp.path().join("state");
        let (daemon, occupied_port) = occupied_loopback_port(42).await;
        let range = free_loopback_range(2, occupied_port);
        let config = write_range_node_config(temp.path(), &state, occupied_port, range, true);
        let governance = test_governance(&state, false);
        let (ctx, runtime) = governance
            .production_with_node_config_and_artifacts(&flake, Some(&config))
            .await
            .unwrap();
        let runtime = runtime.expect("serving runtime");
        let transport = runtime
            .iroh
            .as_ref()
            .expect("standalone serving endpoint bound")
            .clone();
        let sockets = transport.endpoint().bound_sockets();
        assert_eq!(sockets.len(), 1, "exactly one loopback socket bound");
        let bound_port = sockets[0].port();
        assert_eq!(bound_port, range.start);
        assert_ne!(bound_port, occupied_port);
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let parsed = nod_infrastructure::transport::IrohEndpointTicket::parse(&ticket).unwrap();
        assert!(parsed
            .endpoint_addr()
            .ip_addrs()
            .any(|address| address.port() == bound_port));

        let artifacts = runtime.artifacts.as_ref().expect("artifact runtime");
        assert!(artifacts.data_plane().is_some());
        assert_eq!(artifacts.service().local_ticket(), Some(ticket.as_str()));
        let store = runtime.store_path_service().expect("store-path runtime");
        assert_eq!(
            store.options().local_ticket.as_deref(),
            Some(ticket.as_str())
        );
        assert!(runtime.protocol_server.is_some());

        // The other range port is still free: only one endpoint was bound for
        // the shared artifact/store/node-protocol runtime.
        let other_port = if bound_port == range.start {
            range.end
        } else {
            range.start
        };
        let probe_config = nod_domain::node_config::IrohTransportConfig {
            enabled: true,
            relay_mode: nod_domain::node_config::IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            port: other_port,
            ..Default::default()
        };
        let probe = IrohTransport::bind(&probe_config, &NodeKeypair::from_secret_bytes([43; 32]))
            .await
            .expect("unused range port must not be bound by the standalone runtime");
        probe.close().await.unwrap();

        // AppContext/lazy-client shutdown must not close the runtime-owned
        // shared serving endpoint.
        ctx.shutdown().await;
        governance.shutdown().await;
        assert!(
            !transport.is_closed(),
            "lazy-client/context shutdown must leave the serving endpoint open"
        );
        assert!(transport.status().ready);

        runtime.shutdown().await;
        assert!(
            transport.is_closed(),
            "runtime shutdown must close its standalone serving endpoint"
        );
        daemon.close().await.unwrap();
    }

    #[tokio::test]
    async fn second_store_runtime_gets_next_free_range_port_and_tickets_differ() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let (daemon, occupied_port) = occupied_loopback_port(44).await;
        let range = free_loopback_range(2, occupied_port);
        let config_path = write_range_node_config(temp.path(), &state, occupied_port, range, false);
        let node_config = load_node_config(Some(&config_path)).unwrap();

        let first = start_store_path_runtime(&node_config, true).await.unwrap();
        let second = start_store_path_runtime(&node_config, true).await.unwrap();
        let first_iroh = first.iroh.as_ref().expect("first endpoint").clone();
        let second_iroh = second.iroh.as_ref().expect("second endpoint").clone();
        let first_port = first_iroh
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .unwrap()
            .port();
        let second_port = second_iroh
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .unwrap()
            .port();
        let mut ports = vec![first_port, second_port];
        ports.sort_unstable();
        assert_eq!(ports, vec![range.start, range.end]);
        let first_ticket = first_iroh.ticket().unwrap().encode().unwrap();
        let second_ticket = second_iroh.ticket().unwrap().encode().unwrap();
        assert_ne!(first_ticket, second_ticket);
        assert_eq!(
            first.service().options().local_ticket.as_deref(),
            Some(first_ticket.as_str())
        );
        assert_eq!(
            second.service().options().local_ticket.as_deref(),
            Some(second_ticket.as_str())
        );
        let first_ticket_parsed =
            nod_infrastructure::transport::IrohEndpointTicket::parse(&first_ticket).unwrap();
        assert!(first_ticket_parsed
            .endpoint_addr()
            .ip_addrs()
            .any(|address| address.port() == first_port));

        first.shutdown().await;
        assert!(
            first_iroh.is_closed(),
            "closing the first standalone runtime closes its endpoint"
        );
        assert!(
            !second_iroh.is_closed(),
            "the second standalone runtime keeps its own endpoint"
        );
        second.shutdown().await;
        assert!(second_iroh.is_closed());
        daemon.close().await.unwrap();
    }

    struct RecordingDeployer {
        activated: Mutex<Vec<(String, PathBuf, String)>>,
    }

    impl RecordingDeployer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                activated: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl DeployerPort for RecordingDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(None)
        }
        async fn deploy_and_activate(
            &self,
            host: &HostEntity,
            closure: &Path,
            action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            self.activated.lock().unwrap().push((
                host.name.clone(),
                closure.to_path_buf(),
                action.to_string(),
            ));
            Ok(DeploymentReport::healthy())
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }
        async fn observe_health(&self, _: &HostEntity) -> Result<HealthVerdict, NodError> {
            Ok(HealthVerdict::Healthy)
        }
    }

    fn nix_available_for_test() -> bool {
        ["nix", "nix-store"].iter().all(|binary| {
            Command::new(binary)
                .arg("--version")
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        })
    }

    fn run_nix_for_test(command: &mut Command) -> String {
        let output = command
            .env("NIX_CONFIG", "build-users-group =")
            .output()
            .expect("nix command runs");
        assert!(
            output.status.success(),
            "command failed: {command:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn pull_permit_range_ticket_rollout_pulls_closure_without_local_self_source() {
        if !nix_available_for_test() {
            eprintln!("skipping: nix CLI not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source_store = temp.path().join("source-store");
        let target_store = temp.path().join("target-store");
        std::fs::create_dir_all(&source_store).unwrap();
        std::fs::create_dir_all(&target_store).unwrap();
        let base_file = temp.path().join("base.txt");
        std::fs::write(&base_file, b"range pull permit base content\n").unwrap();
        let base = run_nix_for_test(
            Command::new("nix-store")
                .arg("--store")
                .arg(&source_store)
                .arg("--add")
                .arg(&base_file),
        );
        let refs_file = temp.path().join("refs.json");
        std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
        let root_file = temp.path().join("root.txt");
        std::fs::write(&root_file, b"range pull permit root content\n").unwrap();
        let root = run_nix_for_test(
            Command::new("nix")
                .arg("store")
                .arg("add-path")
                .arg("--store")
                .arg(&source_store)
                .arg("--references-list-json")
                .arg(&refs_file)
                .arg("--name")
                .arg("nod-range-pull-permit-fixture")
                .arg(&root_file),
        );

        let source_keypair = NodeKeypair::from_secret_bytes([71; 32]);
        let target_keypair = Arc::new(NodeKeypair::from_secret_bytes([72; 32]));
        let source_id = source_keypair.node_id();
        let target_id = target_keypair.node_id();
        let source_key_path = temp.path().join("source.key");
        FileNodeKeyStore::new(&source_key_path)
            .store_atomic(&source_keypair)
            .unwrap();

        let flake = temp.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let source_state = temp.path().join("source-state");
        let (daemon, occupied_port) = occupied_loopback_port(73).await;
        let range = free_loopback_range(2, occupied_port);
        let source_config_path = temp.path().join("source.toml");
        std::fs::write(
            &source_config_path,
            format!(
                r#"
[identity]
key_path = "{}"

[trust]
tenant = "acme"
trust_domain = "default"
trust_anchors = ["{}"]

[state]
root = "{}"

[capabilities]
enabled = ["store.serve"]

[transport.iroh]
enabled = true
relay_mode = "direct_only"
bind_addr = "127.0.0.1"
ipv4 = true
ipv6 = false
port = {occupied_port}
standalone_port_range = {{ start = {}, end = {} }}

[store]
nix_store_root = "{}"

[store.serve]
enabled = true

[store.trust]
trusted_nodes = ["{}"]
require_nix_signatures = false

[peers.target]
node_id = "{}"
store_serve = true
expected_capabilities = ["store.pull"]
"#,
                source_key_path.display(),
                target_id.to_hex(),
                source_state.display(),
                range.start,
                range.end,
                source_store.display(),
                target_id.to_hex(),
                target_id.to_hex(),
            ),
        )
        .unwrap();
        let governance = test_governance(&source_state, true);
        let (source_ctx, source_runtime) = governance
            .production_with_node_config_and_artifacts(&flake, Some(&source_config_path))
            .await
            .unwrap();
        let source_runtime = source_runtime.expect("standalone serving runtime");
        let source_transport = source_runtime
            .iroh
            .as_ref()
            .expect("standalone range endpoint")
            .clone();
        let source_bound_port = source_transport
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("standalone endpoint bound socket")
            .port();
        assert!(
            source_bound_port >= range.start && source_bound_port <= range.end,
            "bound port {source_bound_port} must be in {range}"
        );
        assert_ne!(source_bound_port, occupied_port);
        let actual_ticket = source_transport.ticket().unwrap().encode().unwrap();
        let parsed_ticket = IrohEndpointTicket::parse(&actual_ticket).unwrap();
        assert!(parsed_ticket
            .endpoint_addr()
            .ip_addrs()
            .any(|address| address.port() == source_bound_port));
        assert_eq!(
            source_runtime
                .store_path_service()
                .expect("store-path service")
                .options()
                .local_ticket
                .as_deref(),
            Some(actual_ticket.as_str())
        );
        assert!(
            source_runtime.protocol_server.is_some(),
            "serving runtime mounts node protocol store path server"
        );

        let local_node_config = source_ctx
            .node_config()
            .expect("source node config")
            .clone();
        let local_node_id = local_node_config
            .identity
            .node_id
            .clone()
            .expect("source identity node id");
        assert_eq!(local_node_id, source_id.to_hex());

        let stale_ticket = "nod-iroh:v1:stale-configured-fixed-daemon-port".to_string();
        let target_name = "target".to_string();
        let target_state = temp.path().join("target-state");
        let target_config = NodeConfig::parse(&format!(
            r#"
[identity]
node_id = "{}"

[trust]
tenant = "acme"
trust_domain = "default"
trust_anchors = ["{}"]

[state]
root = "{}"

[capabilities]
enabled = ["desired.gitops", "store.pull", "exec.activate", "exec.health", "exec.status"]

[transport.iroh]
enabled = true
relay_mode = "direct_only"
bind_addr = "127.0.0.1"
ipv4 = true
ipv6 = false
port = 0

[store]
nix_store_root = "{}"

[store.trust]
trusted_nodes = ["{}"]
require_nix_signatures = false

[authority]
kind = "local_gitops"

[gitops.pull]
enabled = true
actions = ["switch"]
"#,
            target_id.to_hex(),
            source_id.to_hex(),
            target_state.display(),
            target_store.display(),
            source_id.to_hex(),
        ))
        .unwrap();
        std::fs::create_dir_all(&target_state).unwrap();
        let mut target_host = HostEntity::new(target_name.clone(), "", false);
        target_host.nod_config.node = Some(target_config.clone());

        let target_transport =
            bind_standalone_serving_transport(&target_config, &target_keypair, &[])
                .await
                .unwrap();
        let target_ticket = target_transport.ticket().unwrap().encode().unwrap();
        target_host.peer_endpoint = target_ticket.clone();
        target_host.node_id = Some(target_id);
        target_host.expected_capabilities =
            ["store.pull", "exec.activate", "exec.health", "exec.status"]
                .iter()
                .map(|capability| NodeCapabilityId::parse(capability).unwrap())
                .collect();

        let target_store_runtime = RuntimeStorePath::start(
            &target_config,
            Some(target_keypair.clone()),
            Some(&target_transport),
            None,
        )
        .await
        .unwrap();
        let target_store_service = target_store_runtime.service();

        let identity_store: Arc<dyn IdentityStateStorePort> =
            Arc::new(FileIdentityStateStore::for_state(&target_state));
        let anchors = target_config.peer_trust_anchors().unwrap();
        identity_store
            .save(&IdentityState {
                trust: TrustState::new(Some("acme".into()), Some("default".into()), &anchors),
                ..Default::default()
            })
            .unwrap();
        let permit_store = Arc::new(PrivatePullPermitStore::new(&target_state));
        let pull_runtime = PullPermitRuntime::new(
            permit_store.clone(),
            target_name.clone(),
            vec![GitOpsPullAction::Switch],
        );
        let remote_security = Arc::new(
            RemoteSecurityService::new(
                identity_store,
                Arc::new(PrivateAuthorityStore::new(&target_state)),
                Arc::new(PrivateApprovalStore::new(&target_state)),
                Arc::new(PrivatePlatformPolicyStore::new(&target_state)),
                None,
                &target_config,
            )
            .unwrap()
            .with_pull_permits(pull_runtime.clone()),
        );
        let security = RemoteSecurityService::protocol_context(
            remote_security,
            Arc::new(std::sync::RwLock::new(None)),
            None,
            None,
        );

        let target_policy = Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(&format!(
                r#"
version = 1
default = "deny"

[[rules]]
id = "pull-permit"
actors = ["node:{}"]
capabilities = ["store_pull", "store.pull", "exec.activate", "exec.health", "exec.status"]
effect = "allow"
"#,
                source_id.to_hex()
            ))
            .unwrap(),
        ));
        let target_deployer = RecordingDeployer::new();
        let target_ctx = Arc::new(
            AppContext::new(
                Arc::new(NixCliEvaluator::new()),
                target_deployer.clone(),
                target_deployer.clone(),
            )
            .with_actor(identity::current_actor())
            .with_policy(Some(target_policy))
            .with_state_dir(target_state.clone())
            .with_node_config(target_config.clone())
            .with_node_keypair(target_keypair.clone())
            .with_store_path_service(target_store_service.clone())
            .with_pull_permit_state(permit_store.clone())
            .with_local_rollback_state(Arc::new(PrivateLocalRollbackStore::new(&target_state))),
        );
        let registry = load_capability_registry(&target_config).unwrap();
        let environment = detect_runtime_environment(&target_config);
        let mut descriptor = target_config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".into()],
            &registry,
            &environment,
        );
        descriptor.node_id = target_id.to_hex();
        let target_executor: Arc<dyn CapabilityExecutorPort> = Arc::new(
            LocalCapabilityHandler::new(
                target_ctx.clone(),
                target_state.clone(),
                target_state.clone(),
                target_config.clone(),
                descriptor.clone(),
            )
            .with_enforce_capabilities(false)
            .with_enforce_policy(false)
            .with_journal(false),
        );
        let target_server = NodeProtocolServer::start(
            target_transport.clone(),
            target_config.clone(),
            target_keypair.clone(),
            descriptor,
            target_executor.clone(),
            security,
            None,
        )
        .await
        .unwrap();

        let source_router = source_ctx
            .execution_router()
            .expect("source execution router");
        let closure = nod_domain::closure::RealizedClosure {
            target: target_name.clone(),
            path: PathBuf::from(&root),
            provenance: None,
        };
        let mut local_host = HostEntity::new("dashboard", stale_ticket.clone(), false);
        local_host.node_id = Some(source_id);
        local_host.expected_capabilities = vec![NodeCapabilityId::parse("store.serve").unwrap()];
        local_host.nod_config.node = Some(local_node_config);
        let plan = GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".into(),
            revision: "rev-range-pull".into(),
            source: GitOpsSource {
                remote: "origin".into(),
                branch: "main".into(),
                revision: "rev-range-pull".into(),
                source_path: root.clone(),
                digest: None,
                pinned: true,
            },
            scope: nod_domain::control::ScopeSummary {
                targets: vec![target_name.clone()],
                all: false,
                tag: None,
                role: None,
            },
            targets: Vec::new(),
            build_groups: Vec::new(),
            distribution: vec![GitOpsDistribution {
                host: target_name.clone(),
                target_closure: root.clone(),
                builder: None,
                builder_node_id: None,
                sources: vec![GitOpsDistributionSource {
                    kind: GitOpsDistributionSourceKind::EarlierWaveStore,
                    node_id: Some(source_id.to_hex()),
                    requires_trust: vec![source_id.to_hex()],
                    detail: Some("optional earlier-wave store source".into()),
                }],
            }],
            waves: GitOpsWaves {
                strategy: "all".into(),
                batch_size: 0,
                concurrency: 1,
                fail_fast: false,
                auto_rollback: false,
                canary_host: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
                last_hosts: Vec::new(),
                waves: vec![vec!["dashboard".into()], vec![target_name.clone()]],
            },
            authority: GitOpsAuthority::default(),
            distributed_build: None,
            integrations: Vec::new(),
            config_gate: None,
            plan_hash: String::new(),
        }
        .with_hash();
        let inventory = vec![local_host];
        let unfiltered = earlier_wave_store_sources(&plan, &inventory);
        let unfiltered_sources = unfiltered
            .get(&target_name)
            .expect("plan lists earlier-wave store source without local filter");
        assert_eq!(unfiltered_sources.len(), 1);
        assert_eq!(unfiltered_sources[0].source_ticket, stale_ticket);
        let filtered =
            earlier_wave_store_sources_with_local_node(&plan, &inventory, Some(&local_node_id));
        assert!(
            filtered.get(&target_name).is_none_or(Vec::is_empty),
            "local node id must be excluded from earlier-wave store sources: {filtered:?}"
        );
        let earlier_sources = filtered.get(&target_name).map(Vec::as_slice).unwrap_or(&[]);
        let (digest, sources) = source_router
            .prepare_store_sources_with_digest(&target_host, &closure, earlier_sources)
            .await
            .unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].node_id, source_id);
        assert_eq!(sources[0].source_ticket, actual_ticket);
        assert!(
            sources
                .iter()
                .all(|source| source.source_ticket != stale_ticket),
            "stale configured fixed-port ticket must not be a permit source"
        );
        assert!(parsed_ticket
            .endpoint_addr()
            .ip_addrs()
            .any(|address| address.port() == source_bound_port));

        let permit = source_router
            .issue_pull_permit(
                &target_host,
                PullPermitDraft {
                    plan_hash: plan.plan_hash.clone(),
                    revision: plan.revision.clone(),
                    action: GitOpsPullAction::Switch,
                    expected_closure: root.clone(),
                    expected_closure_digest: digest.clone(),
                    store_sources: sources.clone(),
                    release_authorization: None,
                    authority_epoch: 1,
                    sequence: 1,
                },
            )
            .unwrap();
        assert_eq!(permit.store_sources, sources);
        let ack = source_router
            .send_pull_permit(&target_host, permit.clone())
            .await
            .unwrap();
        assert!(ack.accepted && ack.queued, "permit ack: {ack:?}");
        let queued = permit_store
            .load()
            .await
            .unwrap()
            .expect("permit was queued in target state");
        assert_eq!(queued.pending.len(), 1);
        assert_eq!(queued.pending[0].permit_id, permit.permit_id);
        assert_eq!(queued.pending[0].store_sources, sources);

        let worker =
            PullPermitWorker::new(target_ctx.clone(), pull_runtime.clone(), target_executor);
        let processed = worker.process_pending().await.unwrap();
        assert_eq!(processed, 1);
        let state = permit_store
            .load()
            .await
            .unwrap()
            .expect("permit result state");
        assert!(state.pending.is_empty());
        assert_eq!(state.results.len(), 1);
        assert_eq!(
            state.results[0].status,
            PullPermitExecutionStatus::Succeeded,
            "pull permit result: {:?}",
            state.results[0]
        );
        assert_eq!(state.results[0].stage, "completed");

        let summary = target_store_service.closure_summary(&root).await.unwrap();
        assert_eq!(summary.closure_digest.to_hex(), digest);
        let target_ports = target_store_service.ports();
        assert!(target_ports.nix.query_path_metadata(&root).await.is_ok());
        assert!(target_ports.nix.query_path_metadata(&base).await.is_ok());
        let activated = target_deployer.activated.lock().unwrap().clone();
        assert_eq!(activated.len(), 1);
        assert_eq!(activated[0].0, target_name);
        assert_eq!(activated[0].1, PathBuf::from(&root));
        assert_eq!(activated[0].2, "switch");

        target_server.shutdown().await;
        target_store_runtime.shutdown().await;
        target_transport.close().await.unwrap();
        source_ctx.shutdown().await;
        governance.shutdown().await;
        source_runtime.shutdown().await;
        daemon.close().await.unwrap();
    }
}
