//! Capability execution router: the engine's single route from semantic fleet
//! operations to the local node provider or a remote node peer.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::context::AppContext;
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::closure::{ClosureRequest, RealizedClosure, TargetResult};
use nod_domain::errors::NodError;
use nod_domain::generation::{CopyOptions, CopyReport, GcOptions, GcReport, SystemGeneration};
use nod_domain::health::{DeploymentReport, HealthVerdict};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, RemoteNodePort,
};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::store::StorePort;
use nod_domain::trust::Principal;

/// Routes capability requests to the local node provider or a remote node
/// peer based on the target host, expected capabilities and advertised
/// `NodeDescriptor`.
pub struct ExecutionRouter {
    local: Arc<dyn CapabilityExecutorPort>,
    remote: Arc<dyn RemoteNodePort>,
    actor_chain: Vec<Principal>,
}

impl ExecutionRouter {
    /// Builds a router over a local executor and a remote node transport.
    pub fn new(local: Arc<dyn CapabilityExecutorPort>, remote: Arc<dyn RemoteNodePort>) -> Self {
        Self {
            local,
            remote,
            actor_chain: vec![Principal::local_user("local", None, Vec::new())],
        }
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
        self.local.clone()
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
                .local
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
        self.remote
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
        let descriptor = self.remote.descriptor(&peer).await?;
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
            .local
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

    /// Ensures a closure built locally is available on a remote target by
    /// serving it through the I4 artifact data plane and pulling it on the
    /// target. Best-effort when either side does not advertise the store
    /// capabilities; a missing closure then fails at activation.
    async fn ensure_closure_available(
        &self,
        host: &HostEntity,
        closure: &Path,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<(), NodError> {
        if host.is_self {
            return Ok(());
        }
        let serve = NodeCapabilityId::parse(builtin::STORE_SERVE).expect("builtin capability id");
        let pull = NodeCapabilityId::parse(builtin::STORE_PULL).expect("builtin capability id");
        if !self.local.descriptor().has_capability(&serve) {
            return Ok(());
        }
        if !host.expected_capabilities.is_empty() && !host.expected_capabilities.contains(&pull) {
            return Ok(());
        }
        if let Some(callback) = &progress {
            callback("transfer", Some("serving closure for remote target"), None);
        }
        let served = self
            .local
            .execute_capability(
                CapabilityRequest::new(
                    serve,
                    host.name.clone(),
                    json!({ "paths": [closure.display().to_string()] }),
                )
                .with_actor_chain(self.actor_chain.clone()),
                progress.clone(),
            )
            .await?
            .result;
        let artifacts = served
            .get("artifacts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(artifact) = artifacts.first() else {
            return Ok(());
        };
        let manifest_hash = artifact
            .get("manifest_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                NodError::capability(
                    "capability.precondition",
                    "local store.serve returned no manifest hash",
                )
            })?;
        let source_ticket = served
            .get("source_ticket")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                NodError::transport(
                    "transport.unavailable",
                    "local artifact service has no Iroh source ticket",
                )
            })?;
        self.execute_for_host(
            host,
            pull,
            json!({
                "source": source_ticket,
                "transport": "iroh",
                "manifest_hash": manifest_hash,
                "idempotency_key": format!("deploy:{}:{manifest_hash}", host.name),
            }),
            progress,
        )
        .await?;
        Ok(())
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
            return Ok(self.local.descriptor().has_capability(&capability));
        }
        let peer = host.peer();
        if peer.endpoint.is_none() && peer.node_id.is_none() {
            return Ok(false);
        }
        let descriptor = self.remote.descriptor(&peer).await?;
        Ok(descriptor.has_capability(&capability))
    }

    /// Realizes a batch of closures through a remote builder node's
    /// `exec.build` capability. One capability call is made for the whole
    /// builder group (ADR-071).
    pub async fn realize_closures_on_builder(
        &self,
        builder: &BuilderHost,
        flake_path: &Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
        let builder_host = builder_entity(builder);
        let build_cap =
            NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id");
        let arguments = json!({
            "flake_path": flake_path.display().to_string(),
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
                Some(entry) if entry.get("ok").and_then(Value::as_bool) == Some(true) => entry
                    .get("closure")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .map(|path| RealizedClosure {
                        target: request.target.clone(),
                        path,
                    })
                    .ok_or_else(|| {
                        NodError::capability(
                            "capability.precondition",
                            format!(
                                "exec.build batch result for '{}' contained no closure path",
                                request.target
                            ),
                        )
                    }),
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
    host.expected_capabilities =
        vec![NodeCapabilityId::parse(builtin::EXEC_BUILD).expect("builtin capability id")];
    host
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
        self.ensure_closure_available(host, closure, None).await?;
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
}
