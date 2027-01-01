//! Capability execution router: the engine's single route from semantic fleet
//! operations to the local node provider or a remote node peer.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::context::AppContext;
use crate::rollout::PullPermitDraft;
use nod_domain::artifact::ArtifactHash;
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::closure::{ClosureProvenance, ClosureRequest, RealizedClosure, TargetResult};
use nod_domain::errors::NodError;
use nod_domain::generation::{CopyOptions, CopyReport, GcOptions, GcReport, SystemGeneration};
use nod_domain::health::{DeploymentReport, HealthVerdict};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::node_config::NodeConfig;
use nod_domain::permit::{
    GitOpsPermit, GitOpsPermitAck, StoreClosureSource, DEFAULT_PULL_PERMIT_TTL_SECS,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, RemoteNodePort,
};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::store::StorePort;
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_domain::store_path::{
    path_hash_key, ServedStoreClosure, StoreClosureRef, StorePullReport, StoreServeOutput,
};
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
    store_distribution: RwLock<Option<Arc<dyn StorePathDistributionPort>>>,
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
            store_distribution: RwLock::new(None),
        }
    }

    /// Binds the local store-path distribution service used to verify closure
    /// completeness and digests before activation/distribution.
    pub fn with_store_distribution(self, service: Arc<dyn StorePathDistributionPort>) -> Self {
        self.set_store_distribution(service);
        self
    }

    /// Replaces the bound local store-path distribution service.
    pub fn set_store_distribution(&self, service: Arc<dyn StorePathDistributionPort>) {
        if let Ok(mut slot) = self.store_distribution.write() {
            *slot = Some(service);
        }
    }

    fn store_distribution(&self) -> Option<Arc<dyn StorePathDistributionPort>> {
        self.store_distribution
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    async fn verify_local_closure_complete(
        &self,
        closure: &str,
        expected_digest: Option<&str>,
    ) -> Result<Option<String>, NodError> {
        let service = self.store_distribution().ok_or_else(|| {
            NodError::capability(
                "capability.precondition",
                format!(
                    "local store-path distribution service is unavailable to verify closure {closure}"
                ),
            )
        })?;
        let summary = service.closure_summary(closure).await.map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("local closure {closure} is incomplete or invalid: {error}"),
            )
        })?;
        if let Some(expected) = expected_digest {
            let expected_hash =
                ArtifactHash::parse_hex(expected).map_err(|error| NodError::StorePath {
                    code: "store.invalid".into(),
                    detail: format!("expected closure digest is invalid: {error}"),
                })?;
            if summary.closure_digest != expected_hash {
                return Err(NodError::StorePath {
                    code: "store.closure.mismatch".into(),
                    detail: format!(
                        "local closure {closure} digest {} does not match pinned digest {expected}",
                        summary.closure_digest
                    ),
                });
            }
        }
        Ok(Some(summary.closure_digest.to_hex()))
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

    /// Ensures a realized closure is on `host` before activation using an
    /// ordered path-level store closure pull (direct builder, executor
    /// fallback, optional earlier-wave store peers). No whole-closure artifact
    /// or manifest hash is used.
    pub async fn distribute_closure(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
    ) -> Result<(), NodError> {
        self.distribute_closure_with_peers(host, closure, &[]).await
    }

    /// Like [`Self::distribute_closure`] with deterministic optional
    /// earlier-wave store sources appended as bounded fallback candidates.
    pub async fn distribute_closure_with_peers(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<(), NodError> {
        let closure_str = closure.path.display().to_string();
        if let Some(provenance) = &closure.provenance {
            if provenance.builder == host.name {
                // The target built its own closure locally; verify local
                // completeness and the pinned closure digest before returning.
                let expected_digest = match &provenance.store_closure {
                    Some(reference) => {
                        reference.validate().map_err(|error| NodError::StorePath {
                            code: error.code().to_string(),
                            detail: error.to_string(),
                        })?;
                        if reference.root != closure_str {
                            return Err(NodError::capability(
                                "capability.precondition",
                                format!(
                                    "builder '{}' store closure root {} does not match realized closure {closure_str}",
                                    provenance.builder, reference.root
                                ),
                            ));
                        }
                        if let Some(builder_node) = &provenance.builder_node_id {
                            if builder_node != &reference.source_node_id.to_hex() {
                                return Err(NodError::capability(
                                    "capability.precondition",
                                    format!(
                                        "store closure signer {} does not match builder node {builder_node}",
                                        reference.source_node_id
                                    ),
                                ));
                            }
                        }
                        Some(reference.closure_digest.to_hex())
                    }
                    None => None,
                };
                if host.is_self {
                    self.verify_local_closure_complete(&closure_str, expected_digest.as_deref())
                        .await?;
                }
                return Ok(());
            }
            let reference = provenance.store_closure.as_ref().ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "remote builder '{}' returned no store closure reference for target '{}' closure {closure_str}",
                        provenance.builder, host.name
                    ),
                )
            })?;
            reference.validate().map_err(|error| NodError::StorePath {
                code: error.code().to_string(),
                detail: error.to_string(),
            })?;
            if reference.root != closure_str {
                return Err(NodError::capability(
                    "capability.precondition",
                    format!(
                        "builder '{}' store closure root {} does not match realized closure {closure_str}",
                        provenance.builder, reference.root
                    ),
                ));
            }
            if let Some(builder_node) = &provenance.builder_node_id {
                if builder_node != &reference.source_node_id.to_hex() {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "store closure signer {} does not match builder node {builder_node}",
                            reference.source_node_id
                        ),
                    ));
                }
            }
            let builder_id = reference.source_node_id.to_hex();
            let builder_source = closure_source_from_ref(reference)?;
            if host.is_self {
                if !self.local_trusts_node(Some(&builder_id)) {
                    return Err(NodError::capability(
                        "capability.trust",
                        format!(
                            "executor does not trust builder '{}' ({builder_id}) to pull closure {closure_str}",
                            provenance.builder
                        ),
                    ));
                }
                let sources = ordered_with_earlier(
                    host,
                    vec![builder_source],
                    earlier_sources,
                    self.local_node_id_value(),
                    |node| self.host_permits_source(host, Some(node)),
                );
                let digest = reference.closure_digest.to_hex();
                self.pull_closure_locally(
                    &closure_str,
                    &digest,
                    &sources,
                    &format!(
                        "gitops-pull:{}:{}:{}",
                        self.path_token(&closure_str)?,
                        &digest[..16],
                        sources_idempotency_token(&sources)
                    ),
                )
                .await?;
                return Ok(());
            }
            // Direct builder -> target when target metadata permits the builder
            // (legacy flakes without embedded node metadata defer trust to the
            // target runtime).
            if self.host_permits_source(host, Some(&builder_id)) {
                let sources = ordered_with_earlier(
                    host,
                    vec![builder_source],
                    earlier_sources,
                    self.local_node_id_value(),
                    |node| self.host_permits_source(host, Some(node)),
                );
                if let Err(error) = self
                    .pull_closure_on_host(
                        host,
                        &sources,
                        &closure_str,
                        &reference.closure_digest.to_hex(),
                        &format!(
                            "gitops-deploy:{}:{}:{}:{}",
                            host.name,
                            self.path_token(&closure_str)?,
                            &reference.closure_digest.to_hex()[..16],
                            sources_idempotency_token(&sources)
                        ),
                        "builder",
                    )
                    .await
                {
                    // Direct builder failed (offline/GC/denial): continue with
                    // executor-mediated fallback when permitted.
                    if !self.can_mediate_executor(host, &builder_id) {
                        return Err(error);
                    }
                    return self
                        .executor_mediate_and_pull(host, closure, reference, earlier_sources)
                        .await;
                }
                return Ok(());
            }
            // Fallback: executor pulls from the builder and serves the closure
            // to the target.
            if !self.local_trusts_node(Some(&builder_id)) {
                return Err(NodError::capability(
                    "capability.trust",
                    format!(
                        "target '{}' does not trust builder '{}' ({builder_id}) and executor is not configured to trust the builder",
                        host.name, provenance.builder
                    ),
                ));
            }
            if !self.host_permits_source(host, self.local_node_id().as_deref()) {
                return Err(NodError::capability(
                    "capability.trust",
                    format!(
                        "target '{}' does not trust executor node '{}' for closure distribution",
                        host.name,
                        self.local_node_id().as_deref().unwrap_or("unknown")
                    ),
                ));
            }
            return self
                .executor_mediate_and_pull(host, closure, reference, earlier_sources)
                .await;
        }

        // Local build: verify local completeness/digest before returning or
        // serving the closure to a remote target.
        self.verify_local_closure_complete(&closure_str, None)
            .await?;
        if host.is_self {
            return Ok(());
        }
        self.serve_and_pull(host, &closure_str, earlier_sources)
            .await
    }

    fn can_mediate_executor(&self, host: &HostEntity, builder_id: &str) -> bool {
        self.local_trusts_node(Some(builder_id))
            && self.host_permits_source(host, self.local_node_id().as_deref())
    }

    async fn executor_mediate_and_pull(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
        reference: &StoreClosureRef,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<(), NodError> {
        let closure_str = closure.path.display().to_string();
        let builder_id = reference.source_node_id.to_hex();
        if !self.local_trusts_node(Some(&builder_id)) {
            return Err(NodError::capability(
                "capability.trust",
                format!(
                    "executor does not trust builder '{}' ({builder_id}) to import closure {closure_str}",
                    closure
                        .provenance
                        .as_ref()
                        .map(|provenance| provenance.builder.as_str())
                        .unwrap_or("unknown")
                ),
            ));
        }
        let builder_source = closure_source_from_ref(reference)?;
        let digest = reference.closure_digest.to_hex();
        let sources = [builder_source];
        self.pull_closure_locally(
            &closure_str,
            &digest,
            &sources,
            &format!(
                "gitops-pull:{}:{}:{}",
                self.path_token(&closure_str)?,
                &digest[..16],
                sources_idempotency_token(&sources)
            ),
        )
        .await?;
        self.serve_and_pull(host, &closure_str, earlier_sources)
            .await
    }

    async fn serve_and_pull(
        &self,
        host: &HostEntity,
        closure: &str,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<(), NodError> {
        let reference = self.serve_local_closure(closure, host).await?;
        let executor_node = reference.source_node_id.to_hex();
        if !self.host_permits_source(host, Some(&executor_node)) {
            return Err(NodError::capability(
                "capability.trust",
                format!(
                    "target '{}' does not trust executor node '{executor_node}' for closure distribution",
                    host.name
                ),
            ));
        }
        let source = closure_source_from_ref(&reference)?;
        let sources = ordered_with_earlier(
            host,
            vec![source],
            earlier_sources,
            self.local_node_id_value(),
            |node| self.host_permits_source(host, Some(node)),
        );
        let digest = reference.closure_digest.to_hex();
        self.pull_closure_on_host(
            host,
            &sources,
            closure,
            &digest,
            &format!(
                "gitops-deploy:{}:{}:{}:{}",
                host.name,
                self.path_token(closure)?,
                &digest[..16],
                sources_idempotency_token(&sources)
            ),
            "executor",
        )
        .await
    }

    async fn pull_closure_locally(
        &self,
        closure: &str,
        digest: &str,
        sources: &[StoreClosureSource],
        idempotency_key: &str,
    ) -> Result<(), NodError> {
        let pull = NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id");
        let request_key = format!("{idempotency_key}:local-request");
        let mut request = CapabilityRequest::new(
            pull,
            "local".to_string(),
            store_pull_arguments(sources, closure, digest, idempotency_key),
        )
        .with_idempotency_key(request_key.clone())
        .with_actor_chain(self.actor_chain.clone());
        // Derive the outer capability operation id from the deterministic
        // request material so retries are journal duplicates and can reopen a
        // failed store.pull record instead of conflicting on a fresh uuid.
        request.operation_id = local_pull_operation_id(&request_key, closure, digest, sources);
        let result = self
            .local()
            .execute_capability(request, None)
            .await
            .map_err(|error| {
                NodError::capability(
                    "capability.precondition",
                    format!("executor cannot pull builder closure for {closure}: {error}"),
                )
            })?
            .result;
        verify_pulled_closure(&result, closure, digest)?;
        Ok(())
    }

    async fn pull_closure_on_host(
        &self,
        host: &HostEntity,
        sources: &[StoreClosureSource],
        closure: &str,
        digest: &str,
        idempotency_key: &str,
        source_label: &str,
    ) -> Result<(), NodError> {
        if sources.is_empty() {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "store closure source from {source_label} is unavailable for closure {closure}"
                ),
            ));
        }
        let result = self
            .execute_for_host(
                host,
                NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id"),
                store_pull_arguments(sources, closure, digest, idempotency_key),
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
        verify_pulled_closure(&result, closure, digest)
    }

    async fn serve_local_closure(
        &self,
        path: &str,
        host: &HostEntity,
    ) -> Result<StoreClosureRef, NodError> {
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
                CapabilityRequest::new(serve, host.name.clone(), json!({ "roots": [path] }))
                    .with_actor_chain(self.actor_chain.clone()),
                None,
            )
            .await
            .map_err(|error| NodError::StorePath {
                code: "store.unavailable".into(),
                detail: format!("executor cannot serve closure {path}: {error}"),
            })?
            .result;
        let output: StoreServeOutput = serde_json::from_value(served).map_err(|error| {
            NodError::capability(
                "capability.precondition",
                format!("local store.serve returned an invalid response: {error}"),
            )
        })?;
        let served_root: ServedStoreClosure = output
            .roots
            .iter()
            .find(|root| root.root == path)
            .cloned()
            .or_else(|| output.roots.first().cloned())
            .ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    "local store.serve returned no published closure root",
                )
            })?;
        if served_root.root != path {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "local store.serve published {}, expected {path}",
                    served_root.root
                ),
            ));
        }
        let source_ticket = output.source_ticket.ok_or_else(|| NodError::StorePath {
            code: "store.unavailable".into(),
            detail: format!("local store.serve returned no source ticket for closure {path}"),
        })?;
        let reference = StoreClosureRef {
            root: served_root.root,
            closure_digest: served_root.closure_digest,
            source_node_id: served_root.signer_node_id,
            source_ticket: Some(source_ticket),
        };
        reference.validate().map_err(|error| NodError::StorePath {
            code: error.code().to_string(),
            detail: error.to_string(),
        })?;
        Ok(reference)
    }

    fn host_trusts_node(&self, host: &HostEntity, node_id: Option<&str>) -> bool {
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        host.nod_config.node.as_ref().is_some_and(|node| {
            node.store
                .trust
                .trusted_nodes
                .iter()
                .any(|trusted| trusted.to_hex() == node_id)
        })
    }

    /// Whether target metadata permits `node_id` as a store source. Flakes
    /// without embedded node metadata rely on the target runtime's own store
    /// trust policy (never a lax server grant).
    fn host_permits_source(&self, host: &HostEntity, node_id: Option<&str>) -> bool {
        if host.nod_config.node.is_none() {
            return true;
        }
        self.host_trusts_node(host, node_id)
    }

    fn local_trusts_node(&self, node_id: Option<&str>) -> bool {
        let Some(config) = &self.local_node_config else {
            return true;
        };
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        config
            .store
            .trust
            .trusted_nodes
            .iter()
            .any(|trusted| trusted.to_hex() == node_id)
    }

    fn path_token(&self, path: &str) -> Result<String, NodError> {
        path_hash_key(path).map_err(|error| NodError::StorePath {
            code: error.code().to_string(),
            detail: error.to_string(),
        })
    }

    async fn ensure_builder_source(
        &self,
        builder: &HostEntity,
        source_path: &str,
    ) -> Result<(), NodError> {
        if !source_path.starts_with("/nix/store/") {
            return Ok(());
        }
        let reference = self
            .serve_local_closure(source_path, builder)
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
        let source = closure_source_from_ref(&reference)?;
        let digest = reference.closure_digest.to_hex();
        let idempotency_key = format!(
            "source:{}:{}:{}",
            self.path_token(source_path)?,
            &digest[..16],
            sources_idempotency_token(std::slice::from_ref(&source))
        );
        let pull = NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id");
        let result = self
            .execute_for_host(
                builder,
                pull,
                store_pull_arguments(&[source], source_path, &digest, &idempotency_key),
                None,
            )
            .await
            .map_err(|error| {
                NodError::capability(
                    "capability.trust",
                    format!(
                        "builder '{}' cannot import pinned source {source_path} (check builder store.trust.trusted_nodes): {error}",
                        builder.name
                    ),
                )
            })?;
        verify_pulled_closure(&result, source_path, &digest)?;
        Ok(())
    }

    /// Prepares ordered store-path sources for a pull-permit target.
    ///
    /// A local build is published/served by the executor; a remote builder
    /// store closure is offered directly when the target trusts the builder,
    /// or pulled to the executor and served when only the executor is trusted.
    pub async fn prepare_store_sources(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
    ) -> Result<Vec<StoreClosureSource>, NodError> {
        self.prepare_store_sources_with_peers(host, closure, &[])
            .await
    }

    /// Like [`Self::prepare_store_sources`] with optional trusted earlier-wave
    /// peers appended after primary builder/executor sources.
    pub async fn prepare_store_sources_with_peers(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<Vec<StoreClosureSource>, NodError> {
        Ok(self
            .prepare_store_sources_with_digest(host, closure, earlier_sources)
            .await?
            .1)
    }

    /// Prepares ordered store-path sources together with the pinned closure
    /// digest required by a v2 pull permit.
    pub async fn prepare_store_sources_with_digest(
        &self,
        host: &HostEntity,
        closure: &RealizedClosure,
        earlier_sources: &[StoreClosureSource],
    ) -> Result<(String, Vec<StoreClosureSource>), NodError> {
        let closure_str = closure.path.display().to_string();
        let mut sources = Vec::new();
        let expected_digest: String;
        match &closure.provenance {
            None => {
                let (digest, source) = self
                    .executor_store_source_with_digest(host, &closure_str)
                    .await?;
                expected_digest = digest;
                if !self.host_permits_source(host, Some(&source.node_id.to_hex())) {
                    return Err(NodError::capability(
                        "capability.trust",
                        format!(
                            "target '{}' does not trust executor node '{}'",
                            host.name,
                            source.node_id.to_hex()
                        ),
                    ));
                }
                sources.push(source);
            }
            Some(provenance) => {
                if provenance.builder == host.name {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "pull target '{}' built its own closure; no separate store closure source is available for a permit",
                            host.name
                        ),
                    ));
                }
                let reference = provenance.store_closure.as_ref().ok_or_else(|| {
                    NodError::capability(
                        "capability.precondition",
                        format!(
                            "remote builder '{}' returned no store closure reference for pull target '{}'",
                            provenance.builder, host.name
                        ),
                    )
                })?;
                reference.validate().map_err(|error| NodError::StorePath {
                    code: error.code().to_string(),
                    detail: error.to_string(),
                })?;
                if reference.root != closure_str {
                    return Err(NodError::capability(
                        "capability.precondition",
                        format!(
                            "builder '{}' store closure root {} does not match closure {closure_str}",
                            provenance.builder, reference.root
                        ),
                    ));
                }
                expected_digest = reference.closure_digest.to_hex();
                let builder_id = reference.source_node_id.to_hex();
                if let Some(builder_node) = &provenance.builder_node_id {
                    if builder_node != &builder_id {
                        return Err(NodError::capability(
                            "capability.precondition",
                            format!(
                                "store closure signer {builder_id} does not match builder node {builder_node}"
                            ),
                        ));
                    }
                }
                let builder_trusted = self.host_permits_source(host, Some(&builder_id));
                if builder_trusted {
                    if let Ok(source) = closure_source_from_ref(reference) {
                        sources.push(source);
                    }
                }
                // Executor-mediated fallback/addition: pull the builder closure
                // locally and serve it when target trusts the executor.
                let executor_node = self.local_node_id();
                let executor_trusted_by_target =
                    self.host_permits_source(host, executor_node.as_deref());
                if executor_trusted_by_target && self.local_trusts_node(Some(&builder_id)) {
                    let fallback = async {
                        let builder_source = closure_source_from_ref(reference)?;
                        let digest = reference.closure_digest.to_hex();
                        let sources = [builder_source];
                        self.pull_closure_locally(
                            &closure_str,
                            &digest,
                            &sources,
                            &format!(
                                "gitops-pull:{}:{}:{}",
                                self.path_token(&closure_str)?,
                                &digest[..16],
                                sources_idempotency_token(&sources)
                            ),
                        )
                        .await?;
                        let (served_digest, source) =
                            self.executor_store_source_with_digest(host, &closure_str).await?;
                        if served_digest != expected_digest {
                            return Err(NodError::StorePath {
                                code: "store.closure.mismatch".into(),
                                detail: format!(
                                    "executor store closure digest {served_digest} does not match pinned digest {expected_digest}"
                                ),
                            });
                        }
                        Ok(source)
                    }
                    .await;
                    match fallback {
                        Ok(source) => {
                            if !sources
                                .iter()
                                .any(|existing| existing.node_id == source.node_id)
                            {
                                sources.push(source);
                            }
                        }
                        Err(error) if sources.is_empty() => return Err(error),
                        Err(error) => {
                            tracing::warn!(
                                target = %host.name,
                                %error,
                                "could not prepare executor fallback store source"
                            );
                        }
                    }
                } else if sources.is_empty() {
                    return Err(NodError::capability(
                        "capability.trust",
                        format!(
                            "target '{}' does not trust builder '{}' and executor is not configured to trust the builder",
                            host.name, provenance.builder
                        ),
                    ));
                }
                if sources.is_empty() {
                    return Err(NodError::capability(
                        "capability.trust",
                        format!(
                            "target '{}' does not trust any permitted store closure source for closure {closure_str}",
                            host.name
                        ),
                    ));
                }
            }
        }
        let sources = ordered_with_earlier(
            host,
            sources,
            earlier_sources,
            self.local_node_id_value(),
            |node| self.host_permits_source(host, Some(node)),
        );
        if sources.is_empty() {
            return Err(NodError::capability(
                "capability.precondition",
                format!("no store closure source could be prepared for closure {closure_str}"),
            ));
        }
        Ok((expected_digest, sources))
    }

    async fn executor_store_source_with_digest(
        &self,
        host: &HostEntity,
        closure: &str,
    ) -> Result<(String, StoreClosureSource), NodError> {
        let reference = self.serve_local_closure(closure, host).await?;
        let source = closure_source_from_ref(&reference)?;
        Ok((reference.closure_digest.to_hex(), source))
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

    fn local_node_id_value(&self) -> Option<NodeId> {
        self.local_node_id()
            .and_then(|value| NodeId::parse_hex(&value).ok())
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
            expected_closure_digest: draft.expected_closure_digest,
            store_sources: draft.store_sources,
            release_authorization: draft.release_authorization,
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
        let store_closure_value = entry.get("store_closure").ok_or_else(|| {
            NodError::capability(
                "capability.precondition",
                format!(
                    "remote builder '{}' returned no store closure reference for target '{}'",
                    builder.name, request.target
                ),
            )
        })?;
        let reference: StoreClosureRef = serde_json::from_value(store_closure_value.clone())
            .map_err(|error| {
                NodError::capability(
                    "capability.precondition",
                    format!(
                        "builder '{}' store closure for '{}' is malformed: {error}",
                        builder.name, request.target
                    ),
                )
            })?;
        reference.validate().map_err(|error| NodError::StorePath {
            code: error.code().to_string(),
            detail: format!(
                "builder '{}' store closure for '{}' is invalid: {error}",
                builder.name, request.target
            ),
        })?;
        if reference.root != path.display().to_string() {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "builder '{}' store closure root {} does not match realized closure {} for '{}'",
                    builder.name,
                    reference.root,
                    path.display(),
                    request.target
                ),
            ));
        }
        let reported_builder_node = entry
            .get("builder_node_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| Some(reference.source_node_id.to_hex()))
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
            if reference.source_node_id.to_hex() != expected_node {
                return Err(NodError::capability(
                    "capability.precondition",
                    format!(
                        "builder '{}' store closure for '{}' is served by node {}, expected {expected_node}",
                        builder.name,
                        request.target,
                        reference.source_node_id
                    ),
                ));
            }
        }
        if let Some(reported) = entry.get("builder_node_id").and_then(Value::as_str) {
            if reported != reference.source_node_id.to_hex() {
                return Err(NodError::capability(
                    "capability.precondition",
                    format!(
                        "builder '{}' store closure for '{}' is served by node {}, expected builder node {reported}",
                        builder.name,
                        request.target,
                        reference.source_node_id
                    ),
                ));
            }
        }
        let needs_transfer = request.target != builder.name;
        if needs_transfer && reference.source_ticket.is_none() {
            return Err(NodError::capability(
                "capability.precondition",
                format!(
                    "remote builder '{}' store closure for target '{}' has no source ticket",
                    builder.name, request.target
                ),
            ));
        }
        Ok(RealizedClosure {
            target: request.target.clone(),
            path,
            provenance: Some(ClosureProvenance {
                builder: builder.name.clone(),
                builder_node_id: Some(reference.source_node_id.to_hex()),
                store_closure: Some(reference),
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

    async fn reconcile_remote_activation(
        &self,
        host: &HostEntity,
        closure: &Path,
        action: &str,
        verbose: bool,
        initial_error: NodError,
    ) -> Result<DeploymentReport, NodError> {
        let closure_str = closure.display().to_string();
        let deadline = tokio::time::Instant::now() + REMOTE_ACTIVATION_RECONCILE_TIMEOUT;
        let arguments = json!({
            "host": host,
            "closure": closure_str,
            "action": action,
            "verbose": verbose,
        });
        let mut resent = false;
        loop {
            let status = self
                .execute_json(
                    host,
                    builtin::EXEC_STATUS,
                    json!({ "kind": "activation", "host": host.name }),
                    None,
                )
                .await;
            match status {
                Ok(value) => {
                    let activation = value.get("activation").filter(|value| value.is_object());
                    let current_closure = value.get("current_closure").and_then(Value::as_str);
                    if let Some(activation) = activation {
                        let state = activation
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let matches = activation.get("closure").and_then(Value::as_str)
                            == Some(closure_str.as_str())
                            && activation.get("action").and_then(Value::as_str) == Some(action);
                        if matches {
                            match state {
                                "succeeded" => {
                                    let consistent = activation
                                        .get("consistent")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    if !consistent {
                                        return Err(NodError::deployment(format!(
                                            "activation of {closure_str} on `{}` completed but profile/current-system state is inconsistent",
                                            host.name
                                        )));
                                    }
                                    match self
                                        .execute_json(
                                            host,
                                            builtin::EXEC_HEALTH,
                                            json!({ "host": host.name }),
                                            None,
                                        )
                                        .await
                                    {
                                        Ok(value) => {
                                            return Ok(DeploymentReport {
                                                health: parse_health(&value)?,
                                            })
                                        }
                                        Err(error) if activation_outcome_unknown(&error) => {
                                            if tokio::time::Instant::now() >= deadline {
                                                return Ok(DeploymentReport::unverified(format!(
                                                    "activation succeeded on `{}` but health observation timed out: {error}",
                                                    host.name
                                                )));
                                            }
                                        }
                                        Err(error) => {
                                            return Ok(DeploymentReport::unverified(format!(
                                                "activation succeeded on `{}` but health observation failed: {error}",
                                                host.name
                                            )))
                                        }
                                    }
                                }
                                "failed" => {
                                    let detail = activation
                                        .get("detail")
                                        .and_then(Value::as_str)
                                        .unwrap_or("activation failed");
                                    return Err(NodError::deployment(format!(
                                        "activation of {closure_str} on `{}` failed: {detail}",
                                        host.name
                                    )));
                                }
                                "running" => {}
                                "none" if !resent => {
                                    resent = true;
                                    match self
                                        .execute_json(
                                            host,
                                            builtin::EXEC_ACTIVATE,
                                            arguments.clone(),
                                            None,
                                        )
                                        .await
                                    {
                                        Ok(result) => {
                                            return Ok(DeploymentReport {
                                                health: parse_health(&result)?,
                                            });
                                        }
                                        Err(error) if activation_outcome_unknown(&error) => {}
                                        Err(error) => return Err(error),
                                    }
                                }
                                _ => {}
                            }
                        } else if state == "none" && !resent {
                            resent = true;
                            match self
                                .execute_json(host, builtin::EXEC_ACTIVATE, arguments.clone(), None)
                                .await
                            {
                                Ok(result) => {
                                    return Ok(DeploymentReport {
                                        health: parse_health(&result)?,
                                    });
                                }
                                Err(error) if activation_outcome_unknown(&error) => {}
                                Err(error) => return Err(error),
                            }
                        }
                    } else if current_closure == Some(closure_str.as_str())
                        && matches!(action, "switch" | "test")
                    {
                        // Older targets do not expose activation records; the
                        // live current closure is the observable proof that the
                        // switch applied. Observe health without rolling back.
                        return match self
                            .execute_json(
                                host,
                                builtin::EXEC_HEALTH,
                                json!({ "host": host.name }),
                                None,
                            )
                            .await
                        {
                            Ok(value) => Ok(DeploymentReport {
                                health: parse_health(&value)?,
                            }),
                            Err(error) => Ok(DeploymentReport::unverified(format!(
                                "activation converged on `{}` but health observation failed: {error}",
                                host.name
                            ))),
                        };
                    }
                }
                Err(error) if activation_outcome_unknown(&error) => {}
                Err(error) => return Err(error),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(initial_error);
            }
            tokio::time::sleep(REMOTE_ACTIVATION_RECONCILE_INTERVAL).await;
        }
    }
}

const REMOTE_ACTIVATION_RECONCILE_TIMEOUT: Duration = Duration::from_secs(300);
const REMOTE_ACTIVATION_RECONCILE_INTERVAL: Duration = Duration::from_millis(250);

fn activation_outcome_unknown(error: &NodError) -> bool {
    matches!(
        error,
        NodError::Transport { .. } | NodError::Timeout { .. } | NodError::Unavailable { .. }
    )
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

fn closure_source_from_ref(reference: &StoreClosureRef) -> Result<StoreClosureSource, NodError> {
    let Some(source_ticket) = reference.source_ticket.clone() else {
        return Err(NodError::StorePath {
            code: "store.unavailable".into(),
            detail: format!(
                "store closure reference for {} has no source ticket",
                reference.root
            ),
        });
    };
    let source = StoreClosureSource {
        node_id: reference.source_node_id,
        source_ticket,
    };
    source
        .validate_fields()
        .map_err(|error| NodError::StorePath {
            code: "store.invalid".into(),
            detail: error.to_string(),
        })?;
    Ok(source)
}

fn sources_idempotency_token(sources: &[StoreClosureSource]) -> String {
    let mut material = Vec::new();
    for source in sources {
        material.extend_from_slice(source.node_id.to_hex().as_bytes());
        material.push(0);
        material.extend_from_slice(source.source_ticket.as_bytes());
        material.push(0);
    }
    ArtifactHash::of_bytes(&material).to_hex()[..16].to_string()
}

fn local_pull_operation_id(
    request_key: &str,
    closure: &str,
    digest: &str,
    sources: &[StoreClosureSource],
) -> String {
    let mut material = Vec::new();
    for part in [request_key, closure, digest] {
        material.extend_from_slice(part.as_bytes());
        material.push(0);
    }
    for source in sources {
        material.extend_from_slice(source.node_id.to_hex().as_bytes());
        material.push(0);
        material.extend_from_slice(source.source_ticket.as_bytes());
        material.push(0);
    }
    format!(
        "store_pull_local:{}",
        ArtifactHash::of_bytes(&material).to_hex()
    )
}

fn store_pull_arguments(
    sources: &[StoreClosureSource],
    root: &str,
    digest: &str,
    idempotency_key: &str,
) -> Value {
    let sources: Vec<Value> = sources
        .iter()
        .map(|source| {
            json!({
                "node_id": source.node_id.to_hex(),
                "ticket": source.source_ticket,
            })
        })
        .collect();
    json!({
        "sources": sources,
        "root": root,
        "closure_digest": digest,
        "idempotency_key": idempotency_key,
    })
}

fn ordered_with_earlier<F>(
    _host: &HostEntity,
    mut base: Vec<StoreClosureSource>,
    earlier: &[StoreClosureSource],
    local_node_id: Option<NodeId>,
    mut permitted: F,
) -> Vec<StoreClosureSource>
where
    F: FnMut(&str) -> bool,
{
    for source in earlier {
        // A local serving source must come from the runtime's actual endpoint
        // ticket (in base), never from an inventory `peerEndpoint` that may
        // name the stable daemon port while the standalone runtime bound a
        // fallback range port.
        if local_node_id == Some(source.node_id) {
            continue;
        }
        let node = source.node_id.to_hex();
        if !permitted(&node) {
            continue;
        }
        if base
            .iter()
            .any(|existing| existing.node_id == source.node_id)
        {
            continue;
        }
        if base.len() >= nod_domain::permit::MAX_PERMIT_STORE_SOURCES {
            break;
        }
        base.push(source.clone());
    }
    base
}

pub(crate) fn verify_pulled_closure(
    result: &Value,
    expected_root: &str,
    expected_digest: &str,
) -> Result<(), NodError> {
    let report_root = result.get("root").and_then(Value::as_str).ok_or_else(|| {
        NodError::capability(
            "capability.precondition",
            "store.pull result did not confirm the pulled closure root",
        )
    })?;
    if report_root != expected_root {
        return Err(NodError::capability(
            "capability.precondition",
            format!("store.pull materialized {report_root}, expected closure root {expected_root}"),
        ));
    }
    let actual = result
        .get("closure_digest")
        .and_then(Value::as_str)
        .and_then(|value| ArtifactHash::parse_hex(value).ok())
        .ok_or_else(|| {
            NodError::capability(
                "capability.precondition",
                "store.pull result did not confirm the verified closure digest",
            )
        })?;
    let expected = ArtifactHash::parse_hex(expected_digest).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("expected closure digest is invalid: {error}"),
        )
    })?;
    if actual != expected {
        return Err(NodError::capability(
            "capability.precondition",
            format!("store.pull verified closure digest {actual}, expected {expected}"),
        ));
    }
    Ok(())
}

/// Parses a `StorePullReport` returned by a local `store.pull` capability.
#[allow(dead_code)]
pub(crate) fn parse_store_pull_report(result: &Value) -> Result<StorePullReport, NodError> {
    serde_json::from_value(result.clone()).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("store.pull returned an invalid report: {error}"),
        )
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
            .await;
        match result {
            Ok(result) => {
                let health = parse_health(&result)?;
                Ok(DeploymentReport { health })
            }
            Err(error) if !host.is_self && activation_outcome_unknown(&error) => {
                self.reconcile_remote_activation(host, closure, action, verbose, error)
                    .await
            }
            Err(error) => Err(error),
        }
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
        request_identities: Mutex<Vec<(String, String, String)>>,
        failures: Mutex<std::collections::HashMap<String, usize>>,
        responses: Mutex<std::collections::HashMap<String, Value>>,
    }

    impl ScriptedState {
        fn new(caps: &[&str], responses: &[(&str, Value)]) -> Arc<Self> {
            Arc::new(Self {
                descriptor: descriptor(caps),
                calls: Mutex::new(Vec::new()),
                request_identities: Mutex::new(Vec::new()),
                failures: Mutex::new(std::collections::HashMap::new()),
                responses: Mutex::new(
                    responses
                        .iter()
                        .map(|(capability, value)| (capability.to_string(), value.clone()))
                        .collect(),
                ),
            })
        }

        fn fail_next(&self, capability: &str, count: usize) {
            self.failures
                .lock()
                .unwrap()
                .insert(capability.to_string(), count);
        }

        fn record(&self, request: &CapabilityRequest) -> Result<CapabilityResult, NodError> {
            self.calls.lock().unwrap().push((
                request.capability.as_str().to_string(),
                request.arguments.clone(),
            ));
            self.request_identities.lock().unwrap().push((
                request.capability.as_str().to_string(),
                request.operation_id.clone(),
                request.idempotency_key.clone(),
            ));
            let failing = {
                let mut failures = self.failures.lock().unwrap();
                match failures.get_mut(request.capability.as_str()) {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                }
            };
            if failing {
                return Err(NodError::capability(
                    "store.disk_space",
                    "scripted transient pull failure",
                ));
            }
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

    struct RetryingPullRemote {
        descriptor: NodeDescriptor,
        calls: Mutex<Vec<(String, Value)>>,
        remaining_failures: Mutex<usize>,
        result: Value,
    }

    impl RetryingPullRemote {
        fn new(failures: usize, result: Value) -> Arc<Self> {
            Arc::new(Self {
                descriptor: descriptor(&["store.pull"]),
                calls: Mutex::new(Vec::new()),
                remaining_failures: Mutex::new(failures),
                result,
            })
        }
    }

    #[async_trait]
    impl RemoteNodePort for RetryingPullRemote {
        async fn execute_capability(
            &self,
            _peer: &nod_domain::host::NodePeer,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.calls.lock().unwrap().push((
                request.capability.as_str().to_string(),
                request.arguments.clone(),
            ));
            let mut remaining = self.remaining_failures.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(NodError::capability(
                    "store.disk_space",
                    "simulated transient pull failure",
                ));
            }
            Ok(CapabilityResult {
                result: self.result.clone(),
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

    struct SequenceRemote {
        descriptor: NodeDescriptor,
        calls: Mutex<Vec<(String, Value)>>,
        responses: Mutex<std::collections::VecDeque<Result<Value, NodError>>>,
    }

    impl SequenceRemote {
        fn new(responses: Vec<Result<Value, NodError>>) -> Arc<Self> {
            Arc::new(Self {
                descriptor: descriptor(&[
                    "exec.activate",
                    "exec.status",
                    "exec.health",
                    "exec.probe",
                ]),
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            })
        }
    }

    #[async_trait]
    impl RemoteNodePort for SequenceRemote {
        async fn execute_capability(
            &self,
            _peer: &nod_domain::host::NodePeer,
            request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.calls.lock().unwrap().push((
                request.capability.as_str().to_string(),
                request.arguments.clone(),
            ));
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted remote response");
            response.map(|result| CapabilityResult {
                result,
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

    fn activation_status_response(
        action: &str,
        state: &str,
        consistent: bool,
        detail: Option<&str>,
    ) -> Value {
        json!({
            "host": "target",
            "activation": {
                "state": state,
                "activation_id": "activation-1",
                "host": "target",
                "closure": CLOSURE,
                "action": action,
                "unit": "nod-activate-target-1",
                "started_at": "2026-12-28T00:00:00Z",
                "exit_code": if state == "succeeded" { json!(0) } else { json!(42) },
                "lock_busy": false,
                "current_closure": CLOSURE,
                "profile_closure": CLOSURE,
                "consistent": consistent,
                "detail": detail,
            }
        })
    }

    #[tokio::test]
    async fn remote_activation_transport_loss_reconciles_succeeded_record_and_health() {
        let remote = SequenceRemote::new(vec![
            Err(NodError::transport(
                "transport.unavailable",
                "peer closed the operation stream before a terminal result",
            )),
            Ok(activation_status_response(
                "switch",
                "succeeded",
                true,
                None,
            )),
            Ok(json!({
                "host": "target",
                "health": { "verdict": "healthy" }
            })),
        ]);
        let local = Arc::new(FakeLocal {
            descriptor: descriptor(&[]),
            calls: Mutex::new(Vec::new()),
        });
        let router = ExecutionRouter::new(local, remote.clone());
        let host = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        let report = router
            .deploy_and_activate(&host, Path::new(CLOSURE), "switch", false)
            .await
            .unwrap();
        assert_eq!(report.health, HealthVerdict::Healthy);
        let calls = remote.calls.lock().unwrap();
        let names: Vec<&str> = calls.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["exec.activate", "exec.status", "exec.health"]);
        assert_eq!(calls[1].1["kind"], "activation");
        assert_eq!(calls[2].1["host"], "target");
    }

    #[tokio::test]
    async fn remote_activation_transport_loss_reports_recorded_activation_failure() {
        let remote = SequenceRemote::new(vec![
            Err(NodError::transport(
                "transport.unavailable",
                "peer closed the operation stream before a terminal result",
            )),
            Ok(activation_status_response(
                "switch",
                "failed",
                false,
                Some("activation exited with status 42"),
            )),
        ]);
        let local = Arc::new(FakeLocal {
            descriptor: descriptor(&[]),
            calls: Mutex::new(Vec::new()),
        });
        let router = ExecutionRouter::new(local, remote.clone());
        let host = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        let error = router
            .deploy_and_activate(&host, Path::new(CLOSURE), "switch", false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Deployment { ref detail } if detail.contains("failed") && detail.contains("status 42")),
            "{error:?}"
        );
        assert_eq!(remote.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn remote_activation_typed_failure_is_not_reconciled() {
        let remote = SequenceRemote::new(vec![Err(NodError::capability(
            "capability.precondition",
            "target refused activation",
        ))]);
        let local = Arc::new(FakeLocal {
            descriptor: descriptor(&[]),
            calls: Mutex::new(Vec::new()),
        });
        let router = ExecutionRouter::new(local, remote.clone());
        let host = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        let error = router
            .deploy_and_activate(&host, Path::new(CLOSURE), "switch", false)
            .await
            .unwrap_err();
        assert!(matches!(error, NodError::Capability { .. }), "{error:?}");
        assert_eq!(remote.calls.lock().unwrap().len(), 1);
    }

    fn trust_node_config(trusted: &[&str], node_id: Option<&str>) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.store.trust.trusted_nodes = trusted
            .iter()
            .map(|id| nod_domain::identity::NodeId::parse_hex(id).unwrap())
            .collect();
        config.identity.node_id = node_id.map(str::to_string);
        config
    }

    fn closure_ref(root: &str, node: &str, ticket: &str, digest: &str) -> StoreClosureRef {
        StoreClosureRef {
            root: root.to_string(),
            closure_digest: ArtifactHash::parse_hex(digest).unwrap(),
            source_node_id: nod_domain::identity::NodeId::parse_hex(node).unwrap(),
            source_ticket: Some(ticket.to_string()),
        }
    }

    fn serve_response(root: &str, digest: &str, node: &str, ticket: &str) -> Value {
        json!({
            "roots": [{
                "root": root,
                "closure_digest": digest,
                "path_count": 1,
                "total_nar_bytes": 3,
                "signer_node_id": node,
            }],
            "source_ticket": ticket,
        })
    }

    fn pull_response(root: &str, digest: &str) -> Value {
        json!({ "root": root, "closure_digest": digest })
    }

    fn provenance(
        builder: &str,
        builder_node: &str,
        ticket: &str,
        root: &str,
        digest: &str,
    ) -> ClosureProvenance {
        ClosureProvenance {
            builder: builder.to_string(),
            builder_node_id: Some(builder_node.to_string()),
            store_closure: Some(closure_ref(root, builder_node, ticket, digest)),
        }
    }

    const CLOSURE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
    const DIGEST_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const DIGEST_D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const DIGEST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[tokio::test]
    async fn distribution_prefers_direct_builder_pull_when_target_trusts_builder() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let local_state = ScriptedState::new(&["store.serve", "store.pull"], &[]);
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", pull_response(CLOSURE, DIGEST_B))],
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
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        router.distribute_closure(&target, &closure).await.unwrap();
        let calls = remote_state.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "store.pull");
        assert_eq!(calls[0].1["sources"][0]["node_id"], builder_id);
        assert_eq!(calls[0].1["sources"][0]["ticket"], "ticket-builder");
        assert_eq!(calls[0].1["root"], CLOSURE);
        assert_eq!(calls[0].1["closure_digest"], DIGEST_B);
        assert!(local_state.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deployment_retry_reuses_deterministic_pull_key_after_failure() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let local_state = ScriptedState::new(&["store.serve", "store.pull"], &[]);
        let remote = RetryingPullRemote::new(1, pull_response(CLOSURE, DIGEST_B));
        let router =
            ExecutionRouter::new(Arc::new(ScriptedLocal(local_state.clone())), remote.clone())
                .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[&builder_id], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };

        let first_error = router
            .distribute_closure(&target, &closure)
            .await
            .unwrap_err();
        assert!(
            matches!(&first_error, NodError::Capability { code, detail }
                if code == "capability.precondition"
                    && detail.contains("simulated transient pull failure")),
            "{first_error:?}"
        );

        router.distribute_closure(&target, &closure).await.unwrap();
        let calls = remote.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "store.pull");
        assert_eq!(calls[1].0, "store.pull");
        let first_key = calls[0].1["idempotency_key"]
            .as_str()
            .expect("deterministic pull key");
        let second_key = calls[1].1["idempotency_key"]
            .as_str()
            .expect("deterministic pull key");
        assert_eq!(first_key, second_key);
        assert!(
            first_key.starts_with("gitops-deploy:target:"),
            "key: {first_key}"
        );
        assert!(first_key.contains(&DIGEST_B[..16]), "key: {first_key}");
        assert_eq!(calls[0].1["sources"], calls[1].1["sources"]);
        assert_eq!(calls[0].1["root"], calls[1].1["root"]);
        assert_eq!(calls[0].1["closure_digest"], calls[1].1["closure_digest"]);
        assert!(local_state.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn distribution_falls_back_to_executor_pull_and_serve() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", pull_response(CLOSURE, DIGEST_B)),
                (
                    "store.serve",
                    serve_response(CLOSURE, DIGEST_B, &executor_id, "ticket-executor"),
                ),
            ],
        );
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", pull_response(CLOSURE, DIGEST_B))],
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
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        router.distribute_closure(&target, &closure).await.unwrap();
        let local_calls = local_state.calls.lock().unwrap();
        let local_caps: Vec<&str> = local_calls.iter().map(|(cap, _)| cap.as_str()).collect();
        assert_eq!(local_caps, vec!["store.pull", "store.serve"]);
        assert_eq!(local_calls[0].1["sources"][0]["ticket"], "ticket-builder");
        let remote_calls = remote_state.calls.lock().unwrap();
        assert_eq!(remote_calls.len(), 1);
        assert_eq!(remote_calls[0].1["sources"][0]["ticket"], "ticket-executor");
        assert_eq!(remote_calls[0].1["closure_digest"], DIGEST_B);
    }

    #[tokio::test]
    async fn executor_local_pull_retry_reuses_deterministic_operation_and_key() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", pull_response(CLOSURE, DIGEST_B)),
                (
                    "store.serve",
                    serve_response(CLOSURE, DIGEST_B, &executor_id, "ticket-executor"),
                ),
            ],
        );
        local_state.fail_next("store.pull", 1);
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", pull_response(CLOSURE, DIGEST_B))],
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
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };

        let first_error = router
            .distribute_closure(&target, &closure)
            .await
            .unwrap_err();
        assert!(
            matches!(&first_error, NodError::Capability { code, detail }
                if code == "capability.precondition"
                    && detail.contains("scripted transient pull failure")),
            "{first_error:?}"
        );
        assert!(remote_state.calls.lock().unwrap().is_empty());

        router.distribute_closure(&target, &closure).await.unwrap();
        let identities = local_state.request_identities.lock().unwrap();
        let pull_requests: Vec<&(String, String, String)> = identities
            .iter()
            .filter(|(capability, _, _)| capability == "store.pull")
            .collect();
        assert_eq!(pull_requests.len(), 2);
        assert_eq!(pull_requests[0].1, pull_requests[1].1);
        assert_eq!(pull_requests[0].2, pull_requests[1].2);
        assert!(
            pull_requests[0].1.starts_with("store_pull_local:"),
            "operation_id: {}",
            pull_requests[0].1
        );
        assert!(
            pull_requests[0].2.starts_with("gitops-pull:")
                && pull_requests[0].2.ends_with(":local-request"),
            "idempotency_key: {}",
            pull_requests[0].2
        );
        let remote_calls = remote_state.calls.lock().unwrap();
        assert_eq!(remote_calls.len(), 1);
        assert_eq!(remote_calls[0].0, "store.pull");
        assert_eq!(remote_calls[0].1["closure_digest"], DIGEST_B);
    }

    #[tokio::test]
    async fn store_sources_include_direct_builder_then_executor_fallback() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", pull_response(CLOSURE, DIGEST_B)),
                (
                    "store.serve",
                    serve_response(CLOSURE, DIGEST_B, &executor_id, "ticket-executor"),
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
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        let (digest, sources) = router
            .prepare_store_sources_with_digest(&target, &closure, &[])
            .await
            .unwrap();
        assert_eq!(digest, DIGEST_B);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].node_id.to_hex(), builder_id);
        assert_eq!(sources[0].source_ticket, "ticket-builder");
        assert_eq!(sources[1].node_id.to_hex(), executor_id);
        assert_eq!(sources[1].source_ticket, "ticket-executor");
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
    async fn store_sources_append_trusted_earlier_wave_peers() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let peer_id = NodeKeypair::from_secret_bytes([15; 32]).node_id().to_hex();
        let untrusted_id = NodeKeypair::from_secret_bytes([16; 32]).node_id().to_hex();
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", pull_response(CLOSURE, DIGEST_B)),
                (
                    "store.serve",
                    serve_response(CLOSURE, DIGEST_B, &executor_id, "ticket-executor"),
                ),
            ],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state)),
            Arc::new(ScriptedRemote(ScriptedState::new(&[], &[]))),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(
            &[&builder_id, &executor_id, &peer_id],
            None,
        ));
        let closure = RealizedClosure {
            target: "target".into(),
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        let peer_source = StoreClosureSource {
            node_id: nod_domain::identity::NodeId::parse_hex(&peer_id).unwrap(),
            source_ticket: "ticket-earlier".into(),
        };
        let untrusted_source = StoreClosureSource {
            node_id: nod_domain::identity::NodeId::parse_hex(&untrusted_id).unwrap(),
            source_ticket: "ticket-untrusted".into(),
        };
        let sources = router
            .prepare_store_sources_with_peers(&target, &closure, &[peer_source, untrusted_source])
            .await
            .unwrap();
        let nodes: Vec<String> = sources
            .iter()
            .map(|source| source.node_id.to_hex())
            .collect();
        assert_eq!(nodes, vec![builder_id, executor_id, peer_id]);
    }

    #[tokio::test]
    async fn distribution_passes_ordered_builder_and_earlier_wave_sources_without_artifacts() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let peer_id = NodeKeypair::from_secret_bytes([17; 32]).node_id().to_hex();
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", pull_response(CLOSURE, DIGEST_B))],
        );
        let local_state = ScriptedState::new(&["store.serve", "store.pull"], &[]);
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        let mut target_config = trust_node_config(&[&builder_id, &executor_id, &peer_id], None);
        assert!(!target_config.artifacts.enabled);
        target_config.artifacts.enabled = false;
        target.nod_config.node = Some(target_config);
        let closure = RealizedClosure {
            target: "target".into(),
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        let earlier = StoreClosureSource {
            node_id: nod_domain::identity::NodeId::parse_hex(&peer_id).unwrap(),
            source_ticket: "ticket-earlier".into(),
        };
        router
            .distribute_closure_with_peers(&target, &closure, &[earlier])
            .await
            .unwrap();
        let calls = remote_state.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let sources = calls[0].1["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0]["ticket"], "ticket-builder");
        assert_eq!(sources[1]["ticket"], "ticket-earlier");
        assert_eq!(calls[0].1["root"], CLOSURE);
        assert_eq!(calls[0].1["closure_digest"], DIGEST_B);
        assert!(local_state.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn executor_fallback_passes_earlier_wave_store_source_after_executor() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let peer_id = NodeKeypair::from_secret_bytes([18; 32]).node_id().to_hex();
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[
                ("store.pull", pull_response(CLOSURE, DIGEST_B)),
                (
                    "store.serve",
                    serve_response(CLOSURE, DIGEST_B, &executor_id, "ticket-executor"),
                ),
            ],
        );
        let remote_state = ScriptedState::new(
            &["store.pull"],
            &[("store.pull", pull_response(CLOSURE, DIGEST_B))],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state)),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
        let mut target = HostEntity::new("target", "nod-iroh:v1:ticket", false);
        target.nod_config.node = Some(trust_node_config(&[&executor_id, &peer_id], None));
        let closure = RealizedClosure {
            target: "target".into(),
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        let earlier = StoreClosureSource {
            node_id: nod_domain::identity::NodeId::parse_hex(&peer_id).unwrap(),
            source_ticket: "ticket-earlier".into(),
        };
        router
            .distribute_closure_with_peers(&target, &closure, &[earlier])
            .await
            .unwrap();
        let calls = remote_state.calls.lock().unwrap();
        let sources = calls[0].1["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0]["ticket"], "ticket-executor");
        assert_eq!(sources[1]["ticket"], "ticket-earlier");
    }

    #[tokio::test]
    async fn store_sources_fail_typed_without_permitted_source() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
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
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
            )),
        };
        let error = router
            .prepare_store_sources(&target, &closure)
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
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "builder",
                &builder_id,
                "ticket-builder",
                CLOSURE,
                DIGEST_B,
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
        let expected = CLOSURE;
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
                        "store_closure": closure_ref(
                            expected,
                            &builder_id,
                            "ticket",
                            DIGEST_A
                        )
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
    async fn builder_batch_result_rejects_malformed_closure_and_wrong_builder_node() {
        let builder_id = "b".repeat(64);
        let other_id = "c".repeat(64);
        let expected = CLOSURE;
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
                "missing store closure",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id
                    }]
                }),
                "no store closure reference",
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
                        "store_closure": closure_ref(
                            expected,
                            &other_id,
                            "ticket",
                            DIGEST_A
                        )
                    }]
                }),
                "expected",
            ),
            (
                "wrong closure signer",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id,
                        "store_closure": closure_ref(
                            expected,
                            &other_id,
                            "ticket",
                            DIGEST_A
                        )
                    }]
                }),
                "served by node",
            ),
            (
                "malformed closure digest",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": expected,
                        "builder_node_id": builder_id,
                        "store_closure": {
                            "root": expected,
                            "closure_digest": "not-a-hash",
                            "source_node_id": builder_id,
                            "source_ticket": "ticket"
                        }
                    }]
                }),
                "malformed",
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
                out_path: CLOSURE.into(),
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
    async fn builder_batch_result_verifies_output_path_provenance_and_closure() {
        let builder_id = "b".repeat(64);
        let executor_id = "e".repeat(64);
        let source = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source";
        let expected = CLOSURE;
        let local_state = ScriptedState::new(
            &["store.serve", "store.pull"],
            &[(
                "store.serve",
                serve_response(source, DIGEST_D, &executor_id, "source-ticket"),
            )],
        );
        let remote_state = ScriptedState::new(
            &["store.pull", "exec.build"],
            &[
                ("store.pull", pull_response(source, DIGEST_D)),
                (
                    "exec.build",
                    json!({
                        "builder_node_id": builder_id,
                        "results": [{
                            "target": "target",
                            "ok": true,
                            "closure": expected,
                            "builder_node_id": builder_id,
                            "store_closure": closure_ref(
                                expected,
                                &builder_id,
                                "builder-ticket",
                                DIGEST_A
                            )
                        }]
                    }),
                ),
            ],
        );
        let router = ExecutionRouter::new(
            Arc::new(ScriptedLocal(local_state.clone())),
            Arc::new(ScriptedRemote(remote_state.clone())),
        )
        .with_local_node_config(trust_node_config(&[&builder_id], Some(&executor_id)));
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
            provenance.store_closure.as_ref().unwrap().closure_digest,
            ArtifactHash::parse_hex(DIGEST_A).unwrap()
        );
        {
            let remote_calls = remote_state.calls.lock().unwrap();
            let caps: Vec<&str> = remote_calls.iter().map(|(cap, _)| cap.as_str()).collect();
            assert_eq!(caps, vec!["store.pull", "exec.build"]);
            assert_eq!(remote_calls[1].1["flake_path"], source);
            assert_eq!(remote_calls[0].1["sources"][0]["ticket"], "source-ticket");
            assert_eq!(remote_calls[0].1["root"], source);
            assert_eq!(remote_calls[0].1["closure_digest"], DIGEST_D);
            assert!(remote_calls[0].1["idempotency_key"]
                .as_str()
                .unwrap()
                .starts_with("source:"));
        }

        // Wrong declared output path fails that target.
        let wrong = ScriptedState::new(
            &["exec.build"],
            &[(
                "exec.build",
                json!({
                    "builder_node_id": builder_id,
                    "results": [{
                        "target": "target",
                        "ok": true,
                        "closure": "/nix/store/other",
                        "builder_node_id": builder_id,
                        "store_closure": closure_ref(
                            "/nix/store/other",
                            &builder_id,
                            "ticket",
                            DIGEST_A
                        )
                    }]
                }),
            )],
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
    struct FakeLocalClosureStore {
        summary: Result<
            nod_domain::store_path::StoreClosureSummary,
            nod_domain::store_path::StorePathError,
        >,
    }

    #[async_trait]
    impl StorePathDistributionPort for FakeLocalClosureStore {
        async fn publish_closure(
            &self,
            _root: &str,
            _owner: &str,
            _ttl_secs: Option<u64>,
        ) -> Result<StoreClosureRef, nod_domain::store_path::StorePathError> {
            Err(nod_domain::store_path::StorePathError::Unavailable(
                "not used".into(),
            ))
        }

        async fn unpublish_closure(
            &self,
            _root: &str,
        ) -> Result<(), nod_domain::store_path::StorePathError> {
            Ok(())
        }

        async fn pull_closure(
            &self,
            _request: nod_domain::store_path::StoreClosurePullRequest,
        ) -> Result<StorePullReport, nod_domain::store_path::StorePathError> {
            Err(nod_domain::store_path::StorePathError::Unavailable(
                "not used".into(),
            ))
        }

        async fn verify_closure_digest(
            &self,
            _reference: &StoreClosureRef,
        ) -> Result<nod_domain::build::model::CanonicalDigest, nod_domain::store_path::StorePathError>
        {
            Err(nod_domain::store_path::StorePathError::Unavailable(
                "not used".into(),
            ))
        }

        async fn materialize_closure(
            &self,
            _reference: &StoreClosureRef,
        ) -> Result<StorePullReport, nod_domain::store_path::StorePathError> {
            Err(nod_domain::store_path::StorePathError::Unavailable(
                "not used".into(),
            ))
        }

        async fn closure_summary(
            &self,
            _root: &str,
        ) -> Result<
            nod_domain::store_path::StoreClosureSummary,
            nod_domain::store_path::StorePathError,
        > {
            match &self.summary {
                Ok(summary) => Ok(summary.clone()),
                Err(error) => Err(error.clone()),
            }
        }
    }

    #[tokio::test]
    async fn local_closure_distribution_verifies_completeness_and_pinned_digest() {
        let self_node = "e".repeat(64);
        let host = HostEntity::new("self", "local", true);
        let closure = RealizedClosure {
            target: "self".into(),
            path: CLOSURE.into(),
            provenance: Some(provenance(
                "self",
                &self_node,
                "ticket-self",
                CLOSURE,
                DIGEST_D,
            )),
        };
        let make_router = |summary| {
            ExecutionRouter::new(
                Arc::new(ScriptedLocal(ScriptedState::new(&[], &[]))),
                Arc::new(ScriptedRemote(ScriptedState::new(&[], &[]))),
            )
            .with_store_distribution(Arc::new(FakeLocalClosureStore { summary }))
        };

        let incomplete = make_router(Err(nod_domain::store_path::StorePathError::Closure(
            "missing local dependency".into(),
        )));
        let error = incomplete
            .distribute_closure(&host, &closure)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.precondition"),
            "{error:?}"
        );

        let complete = make_router(Ok(nod_domain::store_path::StoreClosureSummary {
            root: CLOSURE.into(),
            closure_digest: ArtifactHash::parse_hex(DIGEST_D).unwrap(),
            path_count: 1,
            total_nar_bytes: 3,
        }));
        complete.distribute_closure(&host, &closure).await.unwrap();

        let drifted = make_router(Ok(nod_domain::store_path::StoreClosureSummary {
            root: CLOSURE.into(),
            closure_digest: ArtifactHash::parse_hex(DIGEST_B).unwrap(),
            path_count: 1,
            total_nar_bytes: 3,
        }));
        let error = drifted
            .distribute_closure(&host, &closure)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::StorePath { ref code, .. } if code == "store.closure.mismatch"),
            "{error:?}"
        );

        // A remote target that built its own closure is verified on that
        // target, not against this router's local store.
        let remote_self_build = HostEntity::new("self", "nod-iroh:v1:ticket", false);
        incomplete
            .distribute_closure(&remote_self_build, &closure)
            .await
            .unwrap();
    }

    #[test]
    fn earlier_local_sources_cannot_shadow_the_actual_runtime_ticket() {
        let host = HostEntity::new("target", "nod-iroh:v1:target", false);
        let local_id = NodeId::parse_hex(&"e".repeat(64)).unwrap();
        let builder_id = NodeId::parse_hex(&"b".repeat(64)).unwrap();
        let actual_local = StoreClosureSource {
            node_id: local_id,
            source_ticket: "nod-iroh:v1:actual-range-ticket".into(),
        };
        let stale_local = StoreClosureSource {
            node_id: local_id,
            source_ticket: "nod-iroh:v1:configured-fixed-port".into(),
        };

        // When the runtime's actual local source is already present, the
        // stale inventory ticket is deduped and the actual ticket remains.
        let sources = ordered_with_earlier(
            &host,
            vec![actual_local.clone()],
            std::slice::from_ref(&stale_local),
            Some(local_id),
            |_| true,
        );
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_ticket, "nod-iroh:v1:actual-range-ticket");

        // If base has no local source, a stale configured local peerEndpoint
        // must not be appended as a fallback.
        let builder = StoreClosureSource {
            node_id: builder_id,
            source_ticket: "nod-iroh:v1:builder".into(),
        };
        let sources =
            ordered_with_earlier(&host, vec![builder], &[stale_local], Some(local_id), |_| {
                true
            });
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].node_id, builder_id);
    }

    #[test]
    fn internal_pull_idempotency_tokens_track_source_endpoints() {
        let node = nod_domain::identity::NodeId::parse_hex(&"a".repeat(64)).unwrap();
        let first = StoreClosureSource {
            node_id: node,
            source_ticket: "nod-iroh:v1:first".into(),
        };
        let same = first.clone();
        let moved = StoreClosureSource {
            node_id: node,
            source_ticket: "nod-iroh:v1:second".into(),
        };
        assert_eq!(
            sources_idempotency_token(std::slice::from_ref(&first)),
            sources_idempotency_token(std::slice::from_ref(&same))
        );
        assert_ne!(
            sources_idempotency_token(std::slice::from_ref(&first)),
            sources_idempotency_token(std::slice::from_ref(&moved))
        );
    }
}
