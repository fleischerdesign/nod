//! Capability execution router: the engine's single route from semantic fleet
//! operations to the local node provider or a remote node peer.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::context::AppContext;
use crate::rollout::PullPermitDraft;
use nod_domain::artifact::ArtifactHash;
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::closure::{
    ArtifactTransfer, ClosureProvenance, ClosureRequest, RealizedClosure, TargetResult,
};
use nod_domain::errors::NodError;
use nod_domain::generation::{CopyOptions, CopyReport, GcOptions, GcReport, SystemGeneration};
use nod_domain::health::{DeploymentReport, HealthVerdict};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::node_config::NodeConfig;
use nod_domain::permit::{
    GitOpsPermit, GitOpsPermitAck, PullArtifactSource, DEFAULT_PULL_PERMIT_TTL_SECS,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, RemoteNodePort,
};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::store::StorePort;
use nod_domain::time::now;
use nod_domain::trust::Principal;

/// Routes capability requests to the local node provider or a remote node
/// peer based on the target host, expected capabilities and advertised
/// `NodeDescriptor`.
pub struct ExecutionRouter {
    local: Arc<RwLock<Arc<dyn CapabilityExecutorPort>>>,
    remote: RwLock<Arc<dyn RemoteNodePort>>,
    actor_chain: Vec<Principal>,
    local_node_config: Option<NodeConfig>,
    permit_signer: RwLock<Option<Arc<NodeKeypair>>>,
}

impl ExecutionRouter {
    /// Builds a router over a local executor and a remote node transport.
    pub fn new(local: Arc<dyn CapabilityExecutorPort>, remote: Arc<dyn RemoteNodePort>) -> Self {
        Self {
            local: Arc::new(RwLock::new(local)),
            remote: RwLock::new(remote),
            actor_chain: vec![Principal::local_user("local", None, Vec::new())],
            local_node_config: None,
            permit_signer: RwLock::new(None),
        }
    }

    /// Binds the local node configuration used for artifact trust checks.
    pub fn with_local_node_config(mut self, config: NodeConfig) -> Self {
        self.local_node_config = Some(config);
        self
    }

    /// Binds the node keypair used to sign target-side pull permits.
    pub fn with_node_keypair(self, keypair: Arc<NodeKeypair>) -> Self {
        self.set_node_keypair(keypair);
        self
    }

    /// Replaces the pull permit signing keypair after daemon identity startup.
    pub fn set_node_keypair(&self, keypair: Arc<NodeKeypair>) {
        if let Ok(mut slot) = self.permit_signer.write() {
            *slot = Some(keypair);
        }
    }

    /// Replaces the local executor (the daemon binds its policy/artifact-aware
    /// handler after startup and before workers run).
    pub fn set_local_executor(&self, executor: Arc<dyn CapabilityExecutorPort>) {
        if let Ok(mut slot) = self.local.write() {
            *slot = executor;
        }
    }

    /// Replaces the remote node transport (the daemon binds the single shared
    /// Iroh endpoint after startup so outbound calls never bind a second
    /// endpoint on the configured port).
    pub fn set_remote(&self, remote: Arc<dyn RemoteNodePort>) {
        if let Ok(mut slot) = self.remote.write() {
            *slot = remote;
        }
    }

    fn local(&self) -> Arc<dyn CapabilityExecutorPort> {
        self.local
            .read()
            .map(|slot| slot.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    fn remote(&self) -> Arc<dyn RemoteNodePort> {
        self.remote
            .read()
            .map(|slot| slot.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Binds the actor chain carried by remote operation requests.
    pub fn with_actor_chain(mut self, actor_chain: Vec<Principal>) -> Self {
        if !actor_chain.is_empty() {
            self.actor_chain = actor_chain;
        }
        self
    }

    /// Local capability executor bound to the router.
    pub fn local_executor(&self) -> Arc<dyn CapabilityExecutorPort> {
        self.local()
    }

    /// Executes `capability` for `host`, validating the local effective set or
    /// the remote peer's expected/advertised capabilities.
    pub async fn execute_for_host(
        &self,
        host: &HostEntity,
        capability: NodeCapabilityId,
        arguments: Value,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<Value, NodError> {
        let request = CapabilityRequest::new(capability, host.name.clone(), arguments)
            .with_actor_chain(self.actor_chain.clone());
        self.execute_request_for_host(host, request, progress).await
    }

    /// Executes a fully prepared capability request for `host`, preserving its
    /// actor chain, plan hash, approval assertion, delegation grant and epoch.
    pub async fn execute_request_for_host(
        &self,
        host: &HostEntity,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<Value, NodError> {
        if host.is_self {
            // The local executor owns effective-capability enforcement (the
            // daemon-backed handler enforces its advertised set; the embedded
            // CLI provider intentionally runs with local OS-user authority).
            return self
                .local()
                .execute_capability(request, progress)
                .await
                .map(|result| result.result);
        }

        let peer = host.peer();
        if peer.endpoint.is_none() && peer.node_id.is_none() {
            return Err(NodError::transport(
                "transport.unavailable",
                format!(
                    "host `{}` has no configured node id or peer endpoint",
                    host.name
                ),
            ));
        }
        if !peer.expected_capabilities.is_empty()
            && !peer.expected_capabilities.contains(&request.capability)
        {
            return Err(NodError::capability(
                "capability.unavailable",
                format!(
                    "host `{}` is not expected to provide capability `{}`",
                    host.name, request.capability
                ),
            ));
        }
        self.remote()
            .execute_capability(&peer, request, progress)
            .await
            .map(|result| result.result)
    }

    /// Builds a target's toplevel closure using the target's `exec.build`
    /// capability when available, otherwise the local build provider. A remote
    /// build node selected with `builder` is routed by its own host entry.
    pub async fn build_toplevel_for(
        &self,
        host: &HostEntity,
        flake_path: &Path,
        closure_attr: Option<String>,
        builder: Option<&BuilderHost>,
        verbose: bool,
    ) -> Result<PathBuf, NodError> {
        if let Some(builder) = builder {
            if builder.name != host.name {
                let builder_host = builder_entity(builder);
                self.ensure_builder_source(&builder_host, &flake_path.display().to_string())
                    .await?;
                let result = self
                    .execute_for_host(
                        &builder_host,
                        NodeCapabilityId::parse(builtin::EXEC_BUILD)
                            .expect("builtin capability id"),
                        build_arguments(flake_path, host, closure_attr.clone(), verbose),
                        None,
                    )
                    .await?;
                return parse_closure(&result);
            }
        }

        if host.is_self {
            let result = self
                .execute_for_host(
                    host,
                    NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id"),
                    build_arguments(flake_path, host, closure_attr.clone(), verbose),
                    None,
                )
                .await?;
            return parse_closure(&result);
        }

        // A remote node that advertises exec.build builds its own closure.
        let peer = host.peer();
        let descriptor = self.remote().descriptor(&peer).await?;
        let build_cap =
            NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id");
        if descriptor.has_capability(&build_cap) {
            let result = self
                .execute_for_host(
                    host,
                    build_cap,
                    build_arguments(flake_path, host, closure_attr.clone(), verbose),
                    None,
                )
                .await?;
            return parse_closure(&result);
        }

        // Otherwise the local build provider builds it and deployment will
        // transfer the closure over the artifact data plane.
        let local_host = HostEntity::new(host.name.clone(), "local", true);
        let result = self
            .local()
            .execute_capability(
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id"),
                    local_host.name.clone(),
                    build_arguments(flake_path, host, closure_attr.clone(), verbose),
                )
                .with_actor_chain(self.actor_chain.clone()),
                None,
            )
            .await?;
        parse_closure(&result.result)
    }

    /// Ensures a realized closure is on `host` before activation, choosing a
    /// direct builder artifact pull or an executor-mediated transfer based on
    /// target/executor trust metadata.
    pub async fn distribute_closure(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
    ) -> Result<(), NodError> {
        let closure_str = closure.path.display().to_string();
        if let Some(provenance) = &closure.provenance {
            if provenance.builder == host.name {
                // The target built its own closure locally.
                return Ok(());
            }
            let artifact = provenance.artifact.as_ref().ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "remote builder '{}' returned no artifact metadata for target '{}' closure {closure_str}",
                        provenance.builder, host.name
                    ),
                )
            })?;
            if host.is_self {
                return self
                    .pull_artifact_locally(&closure_str, provenance, artifact)
                    .await;
            }
            let builder_node = provenance
                .builder_node_id
                .clone()
                .or_else(|| artifact.serving_node_id.clone());
            // Direct builder -> target when target metadata explicitly trusts
            // the builder node id.
            if self.host_trusts_node(host, builder_node.as_deref()) {
                return self
                    .pull_artifact_on_host(
                        host,
                        artifact.source_ticket.as_deref(),
                        &artifact.manifest_hash,
                        &closure_str,
                        "builder",
                    )
                    .await;
            }
            // Fallback: executor pulls from the builder and serves the
            // closure to the target.
            if !self.local_trusts_node(builder_node.as_deref()) {
                return Err(NodError::capability(
                    "capability.trust",
                    format!(
                        "target '{}' does not trust builder '{}' ({}) and executor is not configured to trust the builder",
                        host.name,
                        provenance.builder,
                        builder_node.as_deref().unwrap_or("unknown node")
                    ),
                ));
            }
            self.pull_artifact_locally(&closure_str, provenance, artifact)
                .await?;
            return self.serve_and_pull(host, &closure_str).await;
        }

        // Local build: already present on the executor store.
        if host.is_self {
            return Ok(());
        }
        self.serve_and_pull(host, &closure_str).await
    }

    async fn serve_and_pull(&self, host: &HostEntity, closure: &str) -> Result<(), NodError> {
        let served = self.serve_local_path(closure, host).await?;
        let executor_node = served.serving_node_id.clone();
        if !self.host_allows_source(host, executor_node.as_deref()) {
            return Err(NodError::capability(
                "capability.trust",
                format!(
                    "target '{}' does not trust executor node '{}' for closure distribution",
                    host.name,
                    executor_node.as_deref().unwrap_or("unknown")
                ),
            ));
        }
        self.pull_artifact_on_host(
            host,
            served.source_ticket.as_deref(),
            &served.manifest_hash,
            closure,
            "executor",
        )
        .await
    }

    async fn pull_artifact_locally(
        &self,
        closure: &str,
        provenance: &ClosureProvenance,
        artifact: &ArtifactTransfer,
    ) -> Result<(), NodError> {
        let builder_node = provenance
            .builder_node_id
            .clone()
            .or_else(|| artifact.serving_node_id.clone());
        if !self.local_trusts_node(builder_node.as_deref()) {
            return Err(NodError::capability(
                "capability.trust",
                format!(
                    "executor does not trust builder '{}' ({}) to import closure {closure}",
                    provenance.builder,
                    builder_node.as_deref().unwrap_or("unknown")
                ),
            ));
        }
        let Some(source_ticket) = artifact.source_ticket.as_deref() else {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "builder '{}' artifact for {closure} has no source ticket for transfer",
                    provenance.builder
                ),
            ));
        };
        let pull = NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id");
        let result = self
            .local()
            .execute_capability(
                CapabilityRequest::new(
                    pull,
                    "local".to_string(),
                    json!({
                        "source": source_ticket,
                        "transport": "iroh",
                        "manifest_hash": artifact.manifest_hash,
                        "idempotency_key": format!("gitops-pull:{closure}:{}", artifact.manifest_hash),
                    }),
                )
                .with_actor_chain(self.actor_chain.clone()),
                None,
            )
            .await
            .map_err(|error| {
                NodError::capability(
                    "capability.precondition",
                    format!("executor cannot pull builder artifact for {closure}: {error}"),
                )
            })?
            .result;
        verify_pulled_path(&result, closure)?;
        Ok(())
    }

    async fn pull_artifact_on_host(
        &self,
        host: &HostEntity,
        source_ticket: Option<&str>,
        manifest_hash: &str,
        closure: &str,
        source_label: &str,
    ) -> Result<(), NodError> {
        let Some(source_ticket) = source_ticket else {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "artifact source from {source_label} has no source ticket for closure {closure}"
                ),
            ));
        };
        let pull = NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id");
        let result = self
            .execute_for_host(
                host,
                pull,
                json!({
                    "source": source_ticket,
                    "transport": "iroh",
                    "manifest_hash": manifest_hash,
                    "idempotency_key": format!("gitops-deploy:{}:{manifest_hash}", host.name),
                }),
                None,
            )
            .await
            .map_err(|error| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "target '{}' cannot pull closure {closure} from {source_label}: {error}",
                        host.name
                    ),
                )
            })?;
        verify_pulled_path(&result, closure)?;
        Ok(())
    }

    async fn serve_local_path(
        &self,
        path: &str,
        host: &HostEntity,
    ) -> Result<ServedPath, NodError> {
        let serve = NodeCapabilityId::parse(builtin::STORE_SERVE).expect("builtin capability id");
        let local = self.local();
        if !local.descriptor().has_capability(&serve) {
            return Err(NodError::capability(
                "capability.unavailable",
                format!(
                    "executor does not advertise store.serve; cannot distribute closure {path} to target '{}'",
                    host.name
                ),
            ));
        }
        let served = local
            .execute_capability(
                CapabilityRequest::new(serve, host.name.clone(), json!({ "paths": [path] }))
                    .with_actor_chain(self.actor_chain.clone()),
                None,
            )
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.unavailable",
                    format!("executor cannot serve closure {path}: {error}"),
                )
            })?
            .result;
        let artifact = served
            .get("artifacts")
            .and_then(Value::as_array)
            .and_then(|artifacts| artifacts.first())
            .ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    "local store.serve returned no artifact metadata",
                )
            })?;
        let manifest_hash = artifact
            .get("manifest_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    "local store.serve returned no manifest hash",
                )
            })?
            .to_string();
        let source_ticket = served
            .get("source_ticket")
            .and_then(Value::as_str)
            .map(str::to_string);
        let serving_node_id = artifact
            .get("serving_node_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| Some(local.descriptor().node_id))
            .filter(|value| !value.is_empty());
        Ok(ServedPath {
            manifest_hash,
            source_ticket,
            serving_node_id,
        })
    }

    fn host_trusts_node(&self, host: &HostEntity, node_id: Option<&str>) -> bool {
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        host.nod_config.node.as_ref().is_some_and(|node| {
            node.artifacts
                .trusted_nodes
                .iter()
                .any(|trusted| trusted == node_id)
        })
    }

    fn host_allows_source(&self, host: &HostEntity, node_id: Option<&str>) -> bool {
        let Some(node) = &host.nod_config.node else {
            // Legacy flakes without embedded node metadata rely on the
            // target runtime's own trust enforcement.
            return true;
        };
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        node.artifacts
            .trusted_nodes
            .iter()
            .any(|trusted| trusted == node_id)
    }

    fn local_trusts_node(&self, node_id: Option<&str>) -> bool {
        let Some(config) = &self.local_node_config else {
            // No embedded node metadata: let the local artifact capability
            // enforce the configured trust policy.
            return true;
        };
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        config
            .artifacts
            .trusted_nodes
            .iter()
            .any(|trusted| trusted == node_id)
    }

    async fn ensure_builder_source(
        &self,
        builder: &HostEntity,
        source_path: &str,
    ) -> Result<(), NodError> {
        if !source_path.starts_with("/nix/store/") {
            return Ok(());
        }
        let served = self
            .serve_local_path(source_path, builder)
            .await
            .map_err(|error| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "cannot provision pinned source {source_path} to builder '{}': {error}",
                        builder.name
                    ),
                )
            })?;
        let Some(source_ticket) = served.source_ticket.as_deref() else {
            return Err(NodError::artifact(
                "artifact.unavailable",
                format!(
                    "executor artifact service has no source ticket to provision pinned source to builder '{}'",
                    builder.name
                ),
            ));
        };
        let pull = NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id");
        let result = self
            .execute_for_host(
                builder,
                pull,
                json!({
                    "source": source_ticket,
                    "transport": "iroh",
                    "manifest_hash": served.manifest_hash,
                    "idempotency_key": format!(
                        "source:{}:{}:{}",
                        builder.name, source_path, served.manifest_hash
                    ),
                }),
                None,
            )
            .await
            .map_err(|error| {
                NodError::capability(
                    "capability.trust",
                    format!(
                        "builder '{}' cannot import pinned source {source_path} (check builder artifacts/trusted_nodes): {error}",
                        builder.name
                    ),
                )
            })?;
        verify_pulled_path(&result, source_path)?;
        Ok(())
    }

    /// Prepares ordered artifact sources for a pull-permit target.
    ///
    /// A local build is exported/served by the executor; a remote builder
    /// artifact is offered directly when the target trusts the builder, or
    /// pulled to the executor and served when only the executor is trusted.
    pub async fn prepare_pull_artifact_sources(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
    ) -> Result<Vec<PullArtifactSource>, NodError> {
        let closure_str = closure.path.display().to_string();
        let mut sources = Vec::new();
        match &closure.provenance {
            None => {
                sources.push(self.executor_pull_source(host, &closure_str).await?);
            }
            Some(provenance) => {
                if provenance.builder == host.name {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "pull target '{}' built its own closure; no separate artifact source is available for a permit",
                            host.name
                        ),
                    ));
                }
                let builder_node = provenance.builder_node_id.clone().or_else(|| {
                    provenance
                        .artifact
                        .as_ref()
                        .and_then(|artifact| artifact.serving_node_id.clone())
                });
                let builder_trusted = self.host_trusts_node(host, builder_node.as_deref());
                if builder_trusted {
                    if let Some(artifact) = &provenance.artifact {
                        if let Some(source) =
                            builder_pull_source(builder_node.as_deref(), artifact)?
                        {
                            sources.push(source);
                        }
                    }
                }
                // Executor-mediated fallback/addition: pull the builder artifact
                // locally and serve it to a target that trusts the executor.
                let executor_node = self.local_node_id();
                let executor_trusted_by_target =
                    self.host_allows_source(host, executor_node.as_deref());
                if (sources.is_empty() || builder_trusted) && executor_trusted_by_target {
                    if let Some(artifact) = &provenance.artifact {
                        if self.local_trusts_node(builder_node.as_deref()) {
                            let fallback = async {
                                self.pull_artifact_locally(&closure_str, provenance, artifact)
                                    .await?;
                                self.executor_pull_source(host, &closure_str).await
                            }
                            .await;
                            match fallback {
                                Ok(source) => {
                                    if sources.is_empty() || !builder_trusted {
                                        sources.push(source);
                                    } else {
                                        // Keep the direct source first and the
                                        // executor source as ordered fallback.
                                        sources.push(source);
                                    }
                                }
                                Err(error) if sources.is_empty() => return Err(error),
                                Err(error) => {
                                    tracing::warn!(
                                        target = %host.name,
                                        %error,
                                        "could not prepare executor fallback artifact source"
                                    );
                                }
                            }
                        } else if sources.is_empty() {
                            return Err(NodError::capability(
                                "capability.trust",
                                format!(
                                    "target '{}' does not trust builder '{}' and executor is not configured to trust the builder",
                                    host.name,
                                    provenance.builder
                                ),
                            ));
                        }
                    } else if sources.is_empty() {
                        return Err(NodError::capability(
                            "capability.precondition",
                            format!(
                                "remote builder '{}' returned no artifact metadata for pull target '{}'",
                                provenance.builder, host.name
                            ),
                        ));
                    }
                }
                if sources.is_empty() {
                    return Err(NodError::capability(
                        "capability.trust",
                        format!(
                            "target '{}' does not trust any permitted artifact source for closure {closure_str}",
                            host.name
                        ),
                    ));
                }
            }
        }
        if sources.is_empty() {
            return Err(NodError::capability(
                "capability.precondition",
                format!("no artifact source could be prepared for closure {closure_str}"),
            ));
        }
        Ok(sources)
    }

    async fn executor_pull_source(
        &self,
        host: &HostEntity,
        closure: &str,
    ) -> Result<PullArtifactSource, NodError> {
        let served = self.serve_local_path(closure, host).await?;
        let node_id = served
            .serving_node_id
            .clone()
            .or_else(|| self.local_node_id())
            .ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    "executor artifact service reported no serving node id",
                )
            })?;
        let parsed = NodeId::parse_hex(&node_id).map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("executor serving node id is invalid: {error}"),
            )
        })?;
        let source_ticket = served.source_ticket.ok_or_else(|| {
            NodError::artifact(
                "artifact.unavailable",
                "executor artifact service has no source ticket for pull permit",
            )
        })?;
        Ok(PullArtifactSource {
            node_id: parsed,
            source_ticket,
            manifest_hash: served.manifest_hash,
        })
    }

    fn local_node_id(&self) -> Option<String> {
        self.local_node_config
            .as_ref()
            .and_then(|config| config.identity.node_id.clone())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let node_id = self.local().descriptor().node_id;
                (!node_id.is_empty()).then_some(node_id)
            })
    }

    /// Builds and signs a pull permit for `host`.
    pub fn issue_pull_permit(
        &self,
        host: &HostEntity,
        draft: PullPermitDraft,
    ) -> Result<GitOpsPermit, NodError> {
        let keypair = self
            .permit_signer
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or_else(|| {
                NodError::gitops(
                    "gitops.permit_signer_unavailable",
                    "no node keypair is bound to sign pull permits",
                )
            })?;
        let now_ts = now();
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let trust = self.local_node_config.as_ref().map(|config| &config.trust);
        let mut permit = GitOpsPermit {
            permit_id: uuid::Uuid::new_v4().to_string(),
            plan_hash: draft.plan_hash,
            revision: draft.revision,
            target_host: host.name.clone(),
            action: draft.action,
            expected_closure: draft.expected_closure,
            artifact_sources: draft.artifact_sources,
            authority_epoch: draft.authority_epoch,
            sequence: draft.sequence,
            tenant: trust.and_then(|trust| trust.tenant.clone()),
            trust_domain: trust.and_then(|trust| trust.trust_domain.clone()),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(DEFAULT_PULL_PERMIT_TTL_SECS),
            nonce: Nonce::from_bytes(bytes),
            signer: keypair.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        permit.sign(&keypair)?;
        Ok(permit)
    }

    /// Sends a signed permit to a remote target through its node protocol.
    pub async fn send_pull_permit(
        &self,
        host: &HostEntity,
        permit: GitOpsPermit,
    ) -> Result<GitOpsPermitAck, NodError> {
        if host.is_self {
            return Err(NodError::capability(
                "capability.unavailable",
                "local pull permits are executed by the local pull worker; remote permit transport is not used",
            ));
        }
        let peer = host.peer();
        if peer.endpoint.is_none() && peer.node_id.is_none() {
            return Err(NodError::transport(
                "transport.unavailable",
                format!(
                    "pull target `{}` has no configured node id or endpoint",
                    host.name
                ),
            ));
        }
        self.remote().send_gitops_permit(&peer, permit).await
    }

    /// Whether `host`'s advertised descriptor offers `capability`.
    pub async fn host_supports_capability(
        &self,
        host: &HostEntity,
        capability: &str,
    ) -> Result<bool, NodError> {
        let capability = NodeCapabilityId::parse(capability)
            .map_err(|error| NodError::config(error.to_string()))?;
        if host.is_self {
            return Ok(self.local().descriptor().has_capability(&capability));
        }
        let peer = host.peer();
        if peer.endpoint.is_none() && peer.node_id.is_none() {
            return Ok(false);
        }
        let descriptor = self.remote().descriptor(&peer).await?;
        Ok(descriptor.has_capability(&capability))
    }

    /// Realizes a batch of closures through a remote builder node's
    /// `exec.build` capability. One capability call is made for the whole
    /// builder group; pinned source is provisioned first when required and
    /// result provenance/artifact metadata is verified per target.
    pub async fn realize_closures_on_builder(
        &self,
        builder: &BuilderHost,
        flake_path: &Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
        let builder_host = builder_entity(builder);
        let source_path = flake_path.display().to_string();
        self.ensure_builder_source(&builder_host, &source_path)
            .await?;
        let build_cap =
            NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id");
        let arguments = json!({
            "flake_path": source_path,
            "requests": requests,
            "verbose": verbose,
        });
        let result = match self
            .execute_for_host(&builder_host, build_cap, arguments, None)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                return Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Err(error.clone()),
                    })
                    .collect())
            }
        };
        let top_builder_node = result
            .get("builder_node_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let top_source_ticket = result
            .get("source_ticket")
            .and_then(Value::as_str)
            .map(str::to_string);
        let expected_builder_node = match builder.node_id {
            Some(node_id) => Some(node_id.to_hex()),
            None => self
                .remote()
                .descriptor(&builder_host.peer())
                .await
                .ok()
                .map(|descriptor| descriptor.node_id)
                .filter(|node_id| !node_id.is_empty()),
        };
        let entries = match result.get("results").and_then(Value::as_array) {
            Some(entries) => entries,
            None => {
                let error = NodError::capability(
                    "capability.precondition",
                    "exec.build batch result did not contain `results`",
                );
                return Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Err(error.clone()),
                    })
                    .collect());
            }
        };
        let mut results = Vec::with_capacity(requests.len());
        for request in requests {
            let entry = entries
                .iter()
                .find(|entry| entry.get("target").and_then(Value::as_str) == Some(&request.target));
            let result = match entry {
                Some(entry) if entry.get("ok").and_then(Value::as_bool) == Some(true) => self
                    .realize_entry(
                        builder,
                        request,
                        entry,
                        expected_builder_node.as_deref(),
                        &top_builder_node,
                        &top_source_ticket,
                    ),
                Some(entry) => Err(NodError::build_failure(
                    &request.target,
                    entry
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("builder reported a failed realization"),
                )),
                None => Err(NodError::internal(format!(
                    "exec.build batch result omitted target '{}'",
                    request.target
                ))),
            };
            results.push(TargetResult {
                target: request.target.clone(),
                result,
            });
        }
        Ok(results)
    }

    fn realize_entry(
        &self,
        builder: &BuilderHost,
        request: &ClosureRequest,
        entry: &Value,
        expected_builder_node: Option<&str>,
        top_builder_node: &Option<String>,
        top_source_ticket: &Option<String>,
    ) -> Result<RealizedClosure, NodError> {
        let path = entry
            .get("closure")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "exec.build batch result for '{}' contained no closure path",
                        request.target
                    ),
                )
            })?;
        let declared = request.declared.as_ref().ok_or_else(|| {
            NodError::capability(
                "capability.precondition",
                format!(
                    "exec.build request for '{}' has no declared output path to verify",
                    request.target
                ),
            )
        })?;
        if path != declared.out_path {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "builder '{}' realized '{}' at {}, expected declared output {}",
                    builder.name,
                    request.target,
                    path.display(),
                    declared.out_path.display()
                ),
            ));
        }
        let artifact_value = entry.get("artifact");
        let raw_artifact_serving = artifact_value
            .and_then(|value| value.get("serving_node_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut artifact =
            parse_builder_artifact(entry, artifact_value, top_source_ticket, top_builder_node);
        let reported_builder_node = entry
            .get("builder_node_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                artifact_value
                    .and_then(|value| value.get("serving_node_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| top_builder_node.clone());
        if let Some(expected_node) = expected_builder_node {
            match reported_builder_node.as_deref() {
                Some(reported) if reported == expected_node => {}
                Some(reported) => {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "exec.build result for '{}' came from builder node {reported}, expected {expected_node}",
                            request.target
                        ),
                    ));
                }
                None => {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "exec.build result for '{}' lacked builder node provenance",
                            request.target
                        ),
                    ));
                }
            }
            if let Some(serving) = raw_artifact_serving.as_deref() {
                if serving != expected_node {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "builder '{}' artifact for '{}' is served by node {serving}, expected {expected_node}",
                            builder.name, request.target
                        ),
                    ));
                }
            }
            if let Some(artifact_ref) = artifact.as_mut() {
                if artifact_ref.serving_node_id.as_deref() != Some(expected_node) {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "builder '{}' artifact for '{}' is served by node {}, expected {expected_node}",
                            builder.name,
                            request.target,
                            artifact_ref.serving_node_id.as_deref().unwrap_or("unknown")
                        ),
                    ));
                }
            }
        }
        if let Some(artifact_ref) = &artifact {
            if artifact_ref.manifest_hash.trim().is_empty() {
                return Err(NodError::capability(
                    "capability.precondition",
                    format!(
                        "builder '{}' artifact for '{}' has an empty manifest hash",
                        builder.name, request.target
                    ),
                ));
            }
            ArtifactHash::parse_hex(&artifact_ref.manifest_hash).map_err(|error| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "builder '{}' artifact for '{}' has a malformed manifest hash: {error}",
                        builder.name, request.target
                    ),
                )
            })?;
        }
        let needs_artifact = request.target != builder.name;
        if needs_artifact {
            let Some(artifact_ref) = &artifact else {
                return Err(NodError::capability(
                    "capability.precondition",
                    format!(
                        "remote builder '{}' returned no artifact metadata for target '{}'; enable artifacts and store.serve on the builder",
                        builder.name, request.target
                    ),
                ));
            };
            if artifact_ref.source_ticket.is_none() {
                return Err(NodError::capability(
                    "capability.precondition",
                    format!(
                        "remote builder '{}' artifact for target '{}' has no source ticket",
                        builder.name, request.target
                    ),
                ));
            }
        }
        Ok(RealizedClosure {
            target: request.target.clone(),
            path,
            provenance: Some(ClosureProvenance {
                builder: builder.name.clone(),
                builder_node_id: reported_builder_node
                    .or_else(|| expected_builder_node.map(str::to_string))
                    .or_else(|| builder.node_id.map(|id| id.to_hex())),
                artifact,
            }),
        })
    }

    async fn execute_json(
        &self,
        host: &HostEntity,
        capability: &str,
        arguments: Value,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<Value, NodError> {
        let capability = NodeCapabilityId::parse(capability)
            .map_err(|error| NodError::config(error.to_string()))?;
        self.execute_for_host(host, capability, arguments, progress)
            .await
    }
}

fn build_arguments(
    flake_path: &Path,
    host: &HostEntity,
    closure_attr: Option<String>,
    verbose: bool,
) -> Value {
    json!({
        "flake_path": flake_path.display().to_string(),
        "host_name": host.name,
        "closure_attr": closure_attr.or_else(|| host.closure_attr.clone()),
        "verbose": verbose,
    })
}

fn builder_entity(builder: &BuilderHost) -> HostEntity {
    let mut host = HostEntity::new(
        builder.name.clone(),
        builder.peer_endpoint.clone().unwrap_or_default(),
        false,
    );
    host.node_id = builder.node_id;
    host.expected_capabilities = vec![
        NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id"),
        NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id"),
        NodeCapabilityId::parse(builtin::STORE_SERVE).expect("builtin capability id"),
    ];
    host
}

struct ServedPath {
    manifest_hash: String,
    source_ticket: Option<String>,
    serving_node_id: Option<String>,
}

fn builder_pull_source(
    builder_node: Option<&str>,
    artifact: &ArtifactTransfer,
) -> Result<Option<PullArtifactSource>, NodError> {
    let (Some(node_id), Some(source_ticket)) = (builder_node, artifact.source_ticket.as_deref())
    else {
        return Ok(None);
    };
    let parsed = NodeId::parse_hex(node_id).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("builder artifact serving node id is invalid: {error}"),
        )
    })?;
    Ok(Some(PullArtifactSource {
        node_id: parsed,
        source_ticket: source_ticket.to_string(),
        manifest_hash: artifact.manifest_hash.clone(),
    }))
}

pub(crate) fn verify_pulled_path(result: &Value, expected: &str) -> Result<(), NodError> {
    if let Some(imported) = result.get("nix_store_path").and_then(Value::as_str) {
        if imported != expected {
            return Err(NodError::capability(
                "capability.precondition",
                format!("artifact pulled store path {imported}, expected {expected}"),
            ));
        }
        return Ok(());
    }
    let imported = result
        .get("imported_paths")
        .and_then(Value::as_array)
        .is_some_and(|paths| paths.iter().any(|path| path.as_str() == Some(expected)));
    if imported {
        return Ok(());
    }
    Err(NodError::capability(
        "capability.precondition",
        format!("artifact pull did not confirm expected store path {expected}"),
    ))
}

fn parse_builder_artifact(
    entry: &Value,
    artifact_value: Option<&Value>,
    top_source_ticket: &Option<String>,
    top_builder_node: &Option<String>,
) -> Option<ArtifactTransfer> {
    let manifest_hash = entry
        .get("manifest_hash")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            artifact_value
                .and_then(|value| value.get("manifest_hash"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            artifact_value.and_then(|value| {
                // Accept a nested ServedArtifact-shaped object.
                value
                    .get("artifact")
                    .and_then(|nested| nested.get("manifest_hash"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        })?;
    let source_ticket = entry
        .get("source_ticket")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| top_source_ticket.clone());
    let serving_node_id = entry
        .get("builder_node_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            artifact_value
                .and_then(|value| value.get("serving_node_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| top_builder_node.clone());
    let artifact_id = artifact_value
        .and_then(|value| value.get("artifact_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(ArtifactTransfer {
        manifest_hash,
        source_ticket,
        serving_node_id,
        artifact_id,
    })
}

fn parse_closure(value: &Value) -> Result<PathBuf, NodError> {
    value
        .get("closure")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| {
            NodError::capability(
                "capability.precondition",
                "exec.build result did not contain a closure path",
            )
        })
}

fn parse_health(value: &Value) -> Result<HealthVerdict, NodError> {
    let health = value.get("health").cloned().ok_or_else(|| {
        NodError::capability(
            "capability.precondition",
            "health capability result did not contain a verdict",
        )
    })?;
    serde_json::from_value(health).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("invalid health verdict from peer: {error}"),
        )
    })
}

fn parse_generations(value: &Value) -> Result<Vec<SystemGeneration>, NodError> {
    let generations = value.get("generations").cloned().ok_or_else(|| {
        NodError::capability(
            "capability.precondition",
            "generation capability result did not contain generations",
        )
    })?;
    serde_json::from_value(generations).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("invalid generations from peer: {error}"),
        )
    })
}

#[async_trait]
impl DeployerPort for ExecutionRouter {
    async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_PROBE,
                json!({ "host": host.name }),
                None,
            )
            .await?;
        Ok(result
            .get("reachable")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_STATUS,
                json!({ "kind": "current_closure", "host": host.name }),
                None,
            )
            .await?;
        Ok(result
            .get("current_closure")
            .and_then(Value::as_str)
            .map(PathBuf::from))
    }

    async fn deploy_and_activate(
        &self,
        host: &HostEntity,
        closure: &Path,
        action: &str,
        verbose: bool,
    ) -> Result<DeploymentReport, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_ACTIVATE,
                json!({
                    "host": host,
                    "closure": closure.display().to_string(),
                    "action": action,
                    "verbose": verbose,
                }),
                None,
            )
            .await?;
        let health = parse_health(&result)?;
        Ok(DeploymentReport { health })
    }

    async fn rollback(&self, host: &HostEntity) -> Result<(), NodError> {
        let _ = self
            .execute_json(host, builtin::EXEC_ROLLBACK, json!({ "host": host }), None)
            .await?;
        Ok(())
    }

    async fn observe_health(&self, host: &HostEntity) -> Result<HealthVerdict, NodError> {
        let result = self
            .execute_json(host, builtin::EXEC_HEALTH, json!({ "host": host }), None)
            .await?;
        parse_health(&result)
    }

    async fn reboot(&self, host: &HostEntity) -> Result<(), NodError> {
        let _ = self
            .execute_json(
                host,
                builtin::EXEC_ACTIVATE,
                json!({ "host": host, "action": "reboot" }),
                None,
            )
            .await?;
        Ok(())
    }
}

#[async_trait]
impl StorePort for ExecutionRouter {
    async fn list_generations(&self, host: &HostEntity) -> Result<Vec<SystemGeneration>, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_GENERATIONS,
                json!({ "host": host }),
                None,
            )
            .await?;
        parse_generations(&result)
    }

    async fn collect_garbage(
        &self,
        host: &HostEntity,
        options: &GcOptions,
    ) -> Result<GcReport, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_STORE,
                json!({ "action": "collect_garbage", "host": host, "options": options }),
                None,
            )
            .await?;
        serde_json::from_value(result).map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("invalid gc report from peer: {error}"),
            )
        })
    }

    async fn copy_closure(
        &self,
        host: &HostEntity,
        closure: &Path,
        options: &CopyOptions,
    ) -> Result<CopyReport, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_STORE,
                json!({
                    "action": "copy_closure",
                    "host": host,
                    "closure": closure.display().to_string(),
                    "options": options,
                }),
                None,
            )
            .await?;
        serde_json::from_value(result).map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("invalid copy report from peer: {error}"),
            )
        })
    }

    async fn optimize_store(
        &self,
        host: &HostEntity,
    ) -> Result<nod_domain::cache::StoreOptimizeReport, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_STORE,
                json!({ "action": "optimize_store", "host": host }),
                None,
            )
            .await?;
        serde_json::from_value(result).map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("invalid optimize report from peer: {error}"),
            )
        })
    }

    async fn push_cache(
        &self,
        host: &HostEntity,
        closure: &Path,
        cache_uri: &str,
    ) -> Result<nod_domain::cache::CachePushReport, NodError> {
        let result = self
            .execute_json(
                host,
                builtin::EXEC_STORE,
                json!({
                    "action": "push_cache",
                    "host": host,
                    "closure": closure.display().to_string(),
                    "cache_uri": cache_uri,
                }),
                None,
            )
            .await?;
        serde_json::from_value(result).map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("invalid cache push report from peer: {error}"),
            )
        })
    }
}

/// Helper for callers that need to route a catalog capability by host.
pub async fn execute_on_host(
    ctx: &Arc<AppContext>,
    host: &HostEntity,
    capability: &str,
    arguments: Value,
) -> Result<Value, NodError> {
    let router = ctx.execution_router().ok_or_else(|| {
        NodError::capability(
            "capability.unavailable",
            "no capability execution router is bound",
        )
    })?;
    router
        .execute_for_host(
            host,
            NodeCapabilityId::parse(capability)
                .map_err(|error| NodError::config(error.to_string()))?,
            arguments,
            None,
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::AppContext;
    use nod_domain::capability::NodeDescriptor;
    use nod_domain::closure::DeclaredClosure;
    use nod_domain::health::DeploymentReport;
    use nod_domain::ports::capability_executor::CapabilityResult;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use serde_json::json;
    use std::sync::Mutex;

    struct FakeLocal {
        descriptor: NodeDescriptor,
        calls: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl CapabilityExecutorPort for FakeLocal {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.calls
                .lock()
                .unwrap()
                .push((request.capability.as_str().to_string(), request.arguments));
            Ok(CapabilityResult {
                result: json!({ "reachable": true, "closure": "/nix/store/local" }),
                duration_ms: None,
            })
        }

        fn descriptor(&self) -> NodeDescriptor {
            self.descriptor.clone()
        }
    }

    struct FakeRemote {
        descriptor: NodeDescriptor,
        calls: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl RemoteNodePort for FakeRemote {
        async fn execute_capability(
            &self,
            _peer: &nod_domain::host::NodePeer,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.calls
                .lock()
                .unwrap()
                .push((request.capability.as_str().to_string(), request.arguments));
            Ok(CapabilityResult {
                result: json!({ "reachable": true, "closure": "/nix/store/remote" }),
                duration_ms: None,
            })
        }

        async fn descriptor(
            &self,
            _peer: &nod_domain::host::NodePeer,
        ) -> Result<NodeDescriptor, NodError> {
            Ok(self.descriptor.clone())
        }
    }

    fn descriptor(caps: &[&str]) -> NodeDescriptor {
        NodeDescriptor {
            capabilities: caps
                .iter()
                .map(|id| nod_domain::capability::EffectiveCapability {
                    id: NodeCapabilityId::parse(id).unwrap(),
                    version: "1".into(),
                    protocol_features: Vec::new(),
                    limits: Default::default(),
                    preconditions: Vec::new(),
                    stability: Default::default(),
                })
                .collect(),
            ..Default::default()
        }
    }

    struct NoEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoEvaluator {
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
    }

    struct NoDeployer;

    #[async_trait]
    impl DeployerPort for NoDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(None)
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &Path,
            _: &str,
            _: bool,
        ) -> Result<DeploymentReport, NodError> {
            Ok(DeploymentReport::healthy())
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn routes_local_hosts_to_the_local_executor_and_remote_hosts_to_the_peer() {
        let local = Arc::new(FakeLocal {
            descriptor: descriptor(&["exec.probe"]),
            calls: Mutex::new(Vec::new()),
        });
        let remote = Arc::new(FakeRemote {
            descriptor: descriptor(&["exec.probe"]),
            calls: Mutex::new(Vec::new()),
        });
        let router = ExecutionRouter::new(local.clone(), remote.clone());
        let local_host = HostEntity::new("local", "local", true);
        let remote_host = HostEntity::new("atlas", "nod-iroh:v1:ticket", false);

        assert!(router.check_reachability(&local_host).await.unwrap());
        assert!(router.check_reachability(&remote_host).await.unwrap());
        assert_eq!(local.calls.lock().unwrap()[0].0, "exec.probe");
        assert_eq!(remote.calls.lock().unwrap()[0].0, "exec.probe");
    }

    #[tokio::test]
    async fn transport_and_expected_capability_errors_are_typed() {
        let local = Arc::new(FakeLocal {
            descriptor: descriptor(&[]),
            calls: Mutex::new(Vec::new()),
        });
        let remote = Arc::new(FakeRemote {
            descriptor: descriptor(&[]),
            calls: Mutex::new(Vec::new()),
        });
        let router = ExecutionRouter::new(local, remote);
        let local_host = HostEntity::new("local", "local", true);
        assert!(router.check_reachability(&local_host).await.unwrap());

        let no_endpoint = HostEntity::new("atlas", "", false);
        let error = router.check_reachability(&no_endpoint).await.unwrap_err();
        assert!(
            matches!(error, NodError::Transport { ref code, .. } if code == "transport.unavailable")
        );

        let mut expected = HostEntity::new("atlas", "nod-iroh:v1:ticket", false);
        expected.expected_capabilities = vec![NodeCapabilityId::parse("exec.build").unwrap()];
        let error = router.check_reachability(&expected).await.unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.unavailable")
        );
    }

    #[tokio::test]
    async fn remote_build_routes_to_peer_when_advertised() {
        let local = Arc::new(FakeLocal {
            descriptor: descriptor(&["exec.build"]),
            calls: Mutex::new(Vec::new()),
        });
        let remote = Arc::new(FakeRemote {
            descriptor: descriptor(&["exec.build"]),
            calls: Mutex::new(Vec::new()),
        });
        let router = ExecutionRouter::new(local, remote.clone());
        let host = HostEntity::new("atlas", "nod-iroh:v1:ticket", false);
        let closure = router
            .build_toplevel_for(&host, Path::new("/flake"), None, None, false)
            .await
            .unwrap();
        assert_eq!(closure, PathBuf::from("/nix/store/remote"));
        assert_eq!(remote.calls.lock().unwrap()[0].0, "exec.build");
        let _ = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
    }
    struct ScriptedState {
        descriptor: NodeDescriptor,
        calls: Mutex<Vec<(String, Value)>>,
        responses: Mutex<std::collections::HashMap<String, Value>>,
    }

    impl ScriptedState {
        fn new(caps: &[&str], responses: &[(&str, Value)]) -> Arc<Self> {
            Arc::new(Self {
                descriptor: descriptor(caps),
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(
                    responses
                        .iter()
                        .map(|(capability, value)| (capability.to_string(), value.clone()))
                        .collect(),
                ),
            })
        }

        fn record(&self, request: &CapabilityRequest) -> Result<CapabilityResult, NodError> {
            self.calls.lock().unwrap().push((
                request.capability.as_str().to_string(),
                request.arguments.clone(),
            ));
            let response = self
                .responses
                .lock()
                .unwrap()
                .get(request.capability.as_str())
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(CapabilityResult {
                result: response,
                duration_ms: None,
            })
        }
    }

    struct ScriptedLocal(Arc<ScriptedState>);

    #[async_trait]
    impl CapabilityExecutorPort for ScriptedLocal {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.0.record(&request)
        }

        fn descriptor(&self) -> NodeDescriptor {
            self.0.descriptor.clone()
        }
    }

    struct ScriptedRemote(Arc<ScriptedState>);

    #[async_trait]
    impl RemoteNodePort for ScriptedRemote {
        async fn execute_capability(
            &self,
            _peer: &nod_domain::host::NodePeer,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.0.record(&request)
        }

        async fn descriptor(
            &self,
            _peer: &nod_domain::host::NodePeer,
        ) -> Result<NodeDescriptor, NodError> {
            Ok(self.0.descriptor.clone())
        }
    }

    fn trust_node_config(trusted: &[&str], node_id: Option<&str>) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.artifacts.enabled = true;
        config.artifacts.trusted_nodes = trusted.iter().map(|id| id.to_string()).collect();
        config.identity.node_id = node_id.map(str::to_string);
        config
    }

    fn provenance(
        builder: &str,
        builder_node: &str,
        ticket: &str,
        manifest: &str,
    ) -> ClosureProvenance {
        ClosureProvenance {
            builder: builder.to_string(),
            builder_node_id: Some(builder_node.to_string()),
            artifact: Some(ArtifactTransfer {
                manifest_hash: manifest.to_string(),
                source_ticket: Some(ticket.to_string()),
                serving_node_id: Some(builder_node.to_string()),
                artifact_id: Some("artifact".to_string()),
            }),
        }
    }

    #[tokio::test]
    async fn distribution_prefers_direct_builder_pull_when_target_trusts_builder() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let closure_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
        let local_state = ScriptedState::new(&["store.serve", "store.pull"], &[]);
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", json!({"nix_store_path": closure_path}))],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[&builder_id], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: closure_path.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            )),
        };
        router.distribute_closure(&target, &closure).await.unwrap();
        let calls = remote_state.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "store.pull");
        assert_eq!(calls[0].1["source"], "ticket-builder");
        assert_eq!(
            calls[0].1["manifest_hash"],
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        assert!(local_state.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn distribution_falls_back_to_executor_pull_and_serve() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let closure_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", json!({"nix_store_path": closure_path})),
                (
                    "store.serve",
                    json!({
                        "artifacts": [{
                            "manifest_hash": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                            "serving_node_id": executor_id
                        }],
                        "source_ticket": "ticket-executor"
                    }),
                ),
            ],
        );
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", json!({"nix_store_path": closure_path}))],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[&executor_id], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: closure_path.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            )),
        };
        router.distribute_closure(&target, &closure).await.unwrap();
        let local_calls = local_state.calls.lock().unwrap();
        let local_caps: Vec<&str> = local_calls.iter().map(|(cap, _)| cap.as_str()).collect();
        assert_eq!(local_caps, vec!["store.pull", "store.serve"]);
        assert_eq!(local_calls[0].1["source"], "ticket-builder");
        let remote_calls = remote_state.calls.lock().unwrap();
        assert_eq!(remote_calls.len(), 1);
        assert_eq!(remote_calls[0].1["source"], "ticket-executor");
        assert_eq!(
            remote_calls[0].1["manifest_hash"],
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
        );
    }

    #[tokio::test]
    async fn pull_artifact_sources_include_direct_builder_then_executor_fallback() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let closure_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", json!({"nix_store_path": closure_path})),
                (
                    "store.serve",
                    json!({
                        "artifacts": [{
                            "manifest_hash": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                            "serving_node_id": executor_id
                        }],
                        "source_ticket": "ticket-executor"
                    }),
                ),
            ],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(ScriptedState::new(&[], &[]))),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[&builder_id, &executor_id], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: closure_path.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            )),
        };
        let sources = router
            .prepare_pull_artifact_sources(&target, &closure)
            .await
            .unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].node_id.to_hex(), builder_id);
        assert_eq!(sources[0].source_ticket, "ticket-builder");
        assert_eq!(
            sources[0].manifest_hash,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        assert_eq!(sources[1].node_id.to_hex(), executor_id);
        assert_eq!(sources[1].source_ticket, "ticket-executor");
        assert_eq!(
            sources[1].manifest_hash,
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
        );
        let caps: Vec<String> = local_state
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(cap, _)| cap.clone())
            .collect();
        assert_eq!(caps, vec!["store.pull", "store.serve"]);
    }

    #[tokio::test]
    async fn pull_artifact_sources_fail_typed_without_permitted_source() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let closure_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
        let local_state = ScriptedState::new(&["store.serve", "store.pull"], &[]);
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(ScriptedState::new(&[], &[]))),
        )
        .with_local_node_config(trust_node_config(&[], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: closure_path.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            )),
        };
        let error = router
            .prepare_pull_artifact_sources(&target, &closure)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.trust"),
            "{error:?}"
        );
        assert!(local_state.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn distribution_fails_typed_when_no_trust_path_exists() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let local_state = ScriptedState::new(&["store.serve", "store.pull"], &[]);
        let remote_state = ScriptedState::new(&["store.pull"], &[]);
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target".into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            )),
        };
        let error = router
            .distribute_closure(&target, &closure)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.trust"),
            "{error:?}"
        );
        assert!(local_state.calls.lock().unwrap().is_empty());
        assert!(remote_state.calls.lock().unwrap().is_empty());
    }

    struct DeclaredEvaluator {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        out: String,
    }

    #[async_trait]
    impl EvaluatorPort for DeclaredEvaluator {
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
            Err(NodError::internal("build_toplevel must not be called"))
        }
        async fn resolve_closures(
            &self,
            _: &Path,
            requests: &[ClosureRequest],
            _: bool,
        ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(requests
                .iter()
                .map(|request| TargetResult {
                    target: request.target.clone(),
                    result: Ok(DeclaredClosure {
                        target: request.target.clone(),
                        drv_path: PathBuf::from("/nix/store/expected.drv"),
                        out_path: PathBuf::from(&self.out),
                    }),
                })
                .collect())
        }
    }

    #[tokio::test]
    async fn remote_build_resolves_missing_declared_closure_before_dispatch() {
        let builder_id = "b".repeat(64);
        let expected = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-expected";
        let manifest = "a".repeat(64);
        let remote_state = ScriptedState::new(
            &["exec.build"],
            &[(
                "exec.build",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id,
                        "source_ticket": "ticket",
                        "artifact": {
                            "manifest_hash": manifest,
                            "serving_node_id": builder_id
                        }
                    }]
                }),
            )],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(ScriptedState::new(&[], &[]))),
            Arc::new(ScriptedRemote(remote_state.clone())),
        );
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let evaluator = DeclaredEvaluator {
            calls: calls.clone(),
            out: expected.to_string(),
        };
        let ctx = AppContext::new(
            Arc::new(evaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_execution_router(Arc::new(router));
        let builder = BuilderHost {
            name: "builder".into(),
            node_id: Some(nod_domain::identity::NodeId::parse_hex(&builder_id).unwrap()),
            peer_endpoint: Some("nod-iroh:v1:ticket".into()),
        };
        let results = ctx
            .realize_closures(
                Path::new("/flake"),
                &[ClosureRequest::new("target", None)],
                Some(&builder),
                false,
            )
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let realized = results[0].result.as_ref().unwrap();
        assert_eq!(realized.path, PathBuf::from(expected));
        let remote = remote_state.calls.lock().unwrap();
        let exec = remote
            .iter()
            .find(|(capability, _)| capability == "exec.build")
            .expect("exec.build call");
        assert_eq!(exec.1["requests"][0]["declared"]["out_path"], expected);
    }

    #[tokio::test]
    async fn builder_batch_result_rejects_malformed_artifact_and_wrong_builder_node() {
        let builder_id = "b".repeat(64);
        let other_id = "c".repeat(64);
        let expected = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-expected";
        let manifest = "a".repeat(64);
        let builder = BuilderHost {
            name: "builder".into(),
            node_id: Some(nod_domain::identity::NodeId::parse_hex(&builder_id).unwrap()),
            peer_endpoint: Some("nod-iroh:v1:ticket".into()),
        };
        let request = ClosureRequest::with_declared(
            "target",
            None,
            DeclaredClosure {
                target: "target".into(),
                drv_path: "/nix/store/drv.drv".into(),
                out_path: expected.into(),
            },
        );
        type Case = (&'static str, Value, &'static str);
        let cases: Vec<Case> = vec![
            (
                "missing artifact",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id
                    }]
                }),
                "no artifact metadata",
            ),
            (
                "wrong builder node",
                json!({
                    "builder_node_id": other_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": other_id,
                        "source_ticket": "ticket",
                        "artifact": {"manifest_hash": manifest, "serving_node_id": other_id}
                    }]
                }),
                "expected",
            ),
            (
                "wrong artifact signer",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id,
                        "source_ticket": "ticket",
                        "artifact": {"manifest_hash": manifest, "serving_node_id": other_id}
                    }]
                }),
                "served by node",
            ),
            (
                "malformed manifest hash",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id,
                        "source_ticket": "ticket",
                        "artifact": {"manifest_hash": "not-a-hash", "serving_node_id": builder_id}
                    }]
                }),
                "malformed manifest hash",
            ),
        ];
        for (label, response, expected_error) in cases {
            let remote = ScriptedState::new(&["exec.build"], &[("exec.build", response)]);
            let router = ExecutionRouter::new(
                Arc::new(ScriptedLocal(ScriptedState::new(&[], &[]))),
                Arc::new(ScriptedRemote(remote)),
            );
            let results = router
                .realize_closures_on_builder(
                    &builder,
                    Path::new("/flake"),
                    std::slice::from_ref(&request),
                    false,
                )
                .await
                .unwrap();
            let error = results[0].result.as_ref().expect_err(label).to_string();
            assert!(error.contains(expected_error), "{label}: {error}");
        }
    }

    #[tokio::test]
    async fn remote_build_source_provisioning_failure_is_a_typed_capability_error() {
        let builder_id = "b".repeat(64);
        let builder = BuilderHost {
            name: "builder".into(),
            node_id: Some(nod_domain::identity::NodeId::parse_hex(&builder_id).unwrap()),
            peer_endpoint: Some("nod-iroh:v1:ticket".into()),
        };
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(ScriptedState::new(&[], &[]))),
            Arc::new(ScriptedRemote(ScriptedState::new(&["exec.build"], &[]))),
        );
        let request = ClosureRequest::with_declared(
            "target",
            Some("#target".into()),
            DeclaredClosure {
                target: "target".into(),
                drv_path: "/nix/store/drv.drv".into(),
                out_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-expected".into(),
            },
        );
        let error = router
            .realize_closures_on_builder(
                &builder,
                Path::new("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source"),
                std::slice::from_ref(&request),
                false,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code.starts_with("capability.")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn builder_batch_result_verifies_output_path_provenance_and_artifact() {
        let builder_id = "b".repeat(64);
        let source = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source";
        let expected = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-expected";
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[(
                "store.serve",
                json!({
                    "artifacts": [{"manifest_hash": "source-manifest"}],
                    "source_ticket": "source-ticket"
                }),
            )],
        );
        let remote_state = ScriptedState::new(
            &["store.pull", "exec.build"],
            &[
                ("store.pull", json!({"nix_store_path": source})),
                (
                    "exec.build",
                    json!({
                        "builder_node_id": builder_id,
                        "source_ticket": "builder-ticket",
                        "results": [{
                            "target": "target",
                            "ok": true,
                            "closure": expected,
                            "manifest_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "source_ticket": "builder-ticket",
                            "builder_node_id": builder_id,
                            "artifact": {
                                "manifest_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                "serving_node_id": builder_id
                            }
                        }]
                    }),
                ),
            ],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&"e".repeat(64))));
        let builder = BuilderHost {
            name: "builder".into(),
            node_id: Some(nod_domain::identity::NodeId::parse_hex(&builder_id).unwrap()),
            peer_endpoint: Some("nod-iroh:v1:ticket".into()),
        };
        let request = ClosureRequest::with_declared(
            "target",
            None,
            DeclaredClosure {
                target: "target".into(),
                drv_path: "/nix/store/drv.drv".into(),
                out_path: expected.into(),
            },
        );
        let results = router
            .realize_closures_on_builder(&builder, Path::new(source), &[request], false)
            .await
            .unwrap();
        let realized = results[0].result.as_ref().unwrap();
        assert_eq!(realized.path, PathBuf::from(expected));
        let provenance = realized.provenance.as_ref().unwrap();
        assert_eq!(provenance.builder, "builder");
        assert_eq!(
            provenance.artifact.as_ref().unwrap().manifest_hash,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        {
            let remote_calls = remote_state.calls.lock().unwrap();
            let caps: Vec<&str> = remote_calls.iter().map(|(cap, _)| cap.as_str()).collect();
            assert_eq!(caps, vec!["store.pull", "exec.build"]);
            assert_eq!(remote_calls[1].1["flake_path"], source);
            assert_eq!(remote_calls[0].1["source"], "source-ticket");
            assert!(remote_calls[0].1["idempotency_key"]
                .as_str()
                .unwrap()
                .contains("source-manifest"));
        }

        // Wrong declared output path fails that target.
        let wrong = ScriptedState::new(
            &["exec.build"],
            &[(
                "exec.build",
                json!({
                    "results": [{"target": "target", "ok": true, "closure": "/nix/store/other"}]
                }),
            )],
        );
        wrong.responses.lock().unwrap().insert(
            "exec.build".into(),
            json!({
                "builder_node_id": builder_id,
                "results": [{
                    "target": "target",
                    "ok": true,
                    "closure": "/nix/store/other",
                    "builder_node_id": builder_id,
                    "source_ticket": "t",
                    "artifact": {"manifest_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "serving_node_id": builder_id}
                }]
            }),
        );
        let router_bad = ExecutionRouter::new(
            Arc::new(ScriptedLocal(ScriptedState::new(&["store.serve"], &[]))),
            Arc::new(ScriptedRemote(wrong)),
        );
        let request = ClosureRequest::with_declared(
            "target",
            None,
            DeclaredClosure {
                target: "target".into(),
                drv_path: "/nix/store/drv.drv".into(),
                out_path: expected.into(),
            },
        );
        let bad = router_bad
            .realize_closures_on_builder(&builder, Path::new("/flake"), &[request], false)
            .await
            .unwrap();
        assert!(bad[0].result.is_err());
        assert!(bad[0]
            .result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("expected declared output"));
    }
}
