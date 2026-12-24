//! Build-through executor over the existing Iroh node protocol capability
//! contract (`exec.build`).
//!
//! No new transport and no local implicit builds: the configured trusted
//! builder's advertised capabilities are checked over a fresh handshake and
//! the closure is realized by sending the existing `exec.build` request shape
//! with a declared derivation. Output bytes/metadata are fetched separately
//! through the authorized Tier 0 peer cache protocol and verified zero-trust
//! in the application layer.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use nod_domain::cache::build_through::{CacheBuildDispatchRequest, CacheBuildDispatchResult};
use nod_domain::cache::keys::validate_derivation_path;
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::closure::{ClosureRequest, DeclaredClosure};
use nod_domain::errors::NodError;
use nod_domain::host::NodePeer;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::cache_peer::CacheBuildExecutorPort;
use nod_domain::ports::capability_executor::{CapabilityRequest, RemoteNodePort};

use crate::node_protocol::IrohRemoteNodePort;
use crate::transport::IrohTransport;

/// Iroh capability-contract build executor.
pub struct IrohCacheBuildExecutor {
    remote: IrohRemoteNodePort,
}

impl std::fmt::Debug for IrohCacheBuildExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohCacheBuildExecutor")
            .finish_non_exhaustive()
    }
}

impl IrohCacheBuildExecutor {
    /// Binds the executor to the node identity/config and existing Iroh
    /// transport (the same endpoint used for node protocol traffic).
    pub fn new(
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        transport: Arc<IrohTransport>,
    ) -> Self {
        Self {
            remote: IrohRemoteNodePort::new_with_transport(config, keypair, transport),
        }
    }
}

fn builder_peer(request: &CacheBuildDispatchRequest) -> NodePeer {
    NodePeer {
        host: format!("builder:{}", request.builder_node_id.fingerprint()),
        node_id: Some(request.builder_node_id),
        endpoint: Some(request.endpoint.clone()),
        expected_capabilities: request
            .capabilities
            .iter()
            .filter_map(|id| NodeCapabilityId::parse(id).ok())
            .collect(),
    }
}

#[async_trait]
impl CacheBuildExecutorPort for IrohCacheBuildExecutor {
    async fn execute_build(
        &self,
        request: &CacheBuildDispatchRequest,
    ) -> Result<CacheBuildDispatchResult, NodError> {
        validate_derivation_path(&request.deriver)?;
        if request.timeout_secs == 0 {
            return Err(NodError::config(
                "build-through timeout must be greater than zero",
            ));
        }
        let peer = builder_peer(request);
        let timeout = Duration::from_secs(request.timeout_secs);
        let descriptor = tokio::time::timeout(timeout, self.remote.descriptor(&peer))
            .await
            .map_err(|_| NodError::timeout("build-through builder descriptor timed out"))??;
        for capability in &request.capabilities {
            let id = NodeCapabilityId::parse(capability)
                .map_err(|error| NodError::config(error.to_string()))?;
            if !descriptor.has_capability(&id) {
                return Err(NodError::capability(
                    "capability.unavailable",
                    format!(
                        "builder {} does not advertise `{capability}`",
                        request.builder_node_id.fingerprint()
                    ),
                ));
            }
        }
        let declared = DeclaredClosure {
            target: request.target.clone(),
            drv_path: PathBuf::from(&request.deriver),
            out_path: PathBuf::from(&request.store_path),
        };
        let closure_request = ClosureRequest::with_declared(request.target.clone(), None, declared);
        let arguments = json!({
            "requests": [closure_request],
            "verbose": false,
            "timeout_secs": request.timeout_secs,
        });
        let capability = NodeCapabilityId::parse(builtin::EXEC_BUILD)
            .map_err(|error| NodError::config(error.to_string()))?;
        let provider = CapabilityRequest::new(
            capability,
            format!("builder:{}", request.builder_node_id.fingerprint()),
            arguments,
        );
        let result = tokio::time::timeout(
            timeout,
            self.remote.execute_capability(&peer, provider, None),
        )
        .await
        .map_err(|_| NodError::timeout("build-through exec.build timed out"))??
        .result;
        parse_build_result(request, &result)
    }
}

fn parse_build_result(
    request: &CacheBuildDispatchRequest,
    result: &Value,
) -> Result<CacheBuildDispatchResult, NodError> {
    let entries = result
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            NodError::capability(
                "build_through.malformed",
                "exec.build result did not contain `results`",
            )
        })?;
    if entries.len() != 1 {
        return Err(NodError::capability(
            "build_through.malformed",
            "exec.build returned an unexpected number of results",
        ));
    }
    let entry = entries
        .iter()
        .find(|entry| entry.get("target").and_then(Value::as_str) == Some(&request.target))
        .ok_or_else(|| {
            NodError::capability(
                "build_through.malformed",
                "exec.build result omitted the requested target",
            )
        })?;
    if entry.get("ok").and_then(Value::as_bool) != Some(true) {
        let detail = entry
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("builder reported a failed realization");
        return Err(NodError::build_failure(&request.target, detail));
    }
    let closure = entry
        .get("closure")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            NodError::capability(
                "build_through.malformed",
                "exec.build result omitted the realized closure path",
            )
        })?;
    if closure != request.store_path {
        return Err(NodError::capability(
            "build_through.malformed",
            format!(
                "builder returned unexpected closure path (expected {})",
                request.store_path
            ),
        ));
    }
    Ok(CacheBuildDispatchResult {
        builder_node_id: request.builder_node_id,
        closure_paths: vec![closure.to_string()],
    })
}
