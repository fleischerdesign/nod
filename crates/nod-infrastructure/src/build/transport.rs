//! Node-protocol/Iroh adapter for `BuildTransportPort`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::node_protocol::IrohRemoteNodePort;
use nod_domain::build::lease::BuildLease;
use nod_domain::build::message::{
    BuildCancel, BuildClaim, BuildLeaseAck, BuildProgress, BuildStepResultAck,
};
use nod_domain::build::model::BuildStepResult;
use nod_domain::errors::NodError;
use nod_domain::host::NodePeer;
use nod_domain::identity::NodeId;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::build::BuildTransportPort;

/// Bounded wait for build control RPCs (lease, claim, progress, cancel).
///
/// These are short admission/control exchanges; bounded latency lets offline
/// or partitioned peers fail over to another candidate instead of parking the
/// coordinator or builder loop until a stale QUIC connection times out.
const BUILD_CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Signed build-graph message transport over the existing node protocol.
pub struct NodeProtocolBuildTransport {
    client: Arc<IrohRemoteNodePort>,
    peers: BTreeMap<NodeId, NodePeer>,
    result_timeout: Duration,
}

impl NodeProtocolBuildTransport {
    /// Builds a transport resolving peer identities from node config peers.
    pub fn new(client: Arc<IrohRemoteNodePort>, config: &NodeConfig) -> Result<Self, NodError> {
        let mut peers = BTreeMap::new();
        for (name, peer) in &config.peers {
            let node_id = peer.node_id()?;
            peers.insert(
                node_id,
                NodePeer {
                    host: name.clone(),
                    node_id: Some(node_id),
                    endpoint: peer.endpoint.clone(),
                    expected_capabilities: peer.expected_capabilities.clone(),
                },
            );
        }
        let result_timeout = Duration::from_secs(config.build.step_timeout_secs.max(1));
        Ok(Self {
            client,
            peers,
            result_timeout,
        })
    }

    async fn control_rpc<T>(
        label: &str,
        future: impl std::future::Future<Output = Result<T, NodError>>,
    ) -> Result<T, NodError> {
        tokio::time::timeout(BUILD_CONTROL_RPC_TIMEOUT, future)
            .await
            .map_err(|_| {
                NodError::transport(
                    "transport.unavailable",
                    format!("build {label} request timed out"),
                )
            })?
    }

    fn peer(&self, node_id: NodeId) -> Result<&NodePeer, NodError> {
        self.peers.get(&node_id).ok_or_else(|| {
            NodError::transport(
                "transport.unavailable",
                format!("no node peer endpoint configured for builder `{node_id}`"),
            )
        })
    }
}

#[async_trait]
impl BuildTransportPort for NodeProtocolBuildTransport {
    async fn send_lease(
        &self,
        builder_node_id: NodeId,
        lease: &BuildLease,
    ) -> Result<BuildLeaseAck, NodError> {
        let peer = self.peer(builder_node_id)?;
        Self::control_rpc("lease", self.client.send_build_lease(peer, lease)).await
    }

    async fn send_cancel(
        &self,
        builder_node_id: NodeId,
        cancel: &BuildCancel,
    ) -> Result<(), NodError> {
        let peer = self.peer(builder_node_id)?;
        Self::control_rpc("cancel", self.client.send_build_cancel(peer, cancel)).await
    }

    async fn send_progress(
        &self,
        peer_node_id: NodeId,
        progress: &BuildProgress,
    ) -> Result<(), NodError> {
        let peer = self.peer(peer_node_id)?;
        Self::control_rpc("progress", self.client.send_build_progress(peer, progress)).await
    }

    async fn send_step_result(
        &self,
        coordinator_node_id: NodeId,
        result: &BuildStepResult,
    ) -> Result<BuildStepResultAck, NodError> {
        let peer = self.peer(coordinator_node_id)?;
        tokio::time::timeout(
            self.result_timeout,
            self.client.send_build_step_result(peer, result),
        )
        .await
        .map_err(|_| {
            NodError::transport(
                "transport.unavailable",
                "build step result request timed out",
            )
        })?
    }

    async fn send_claim(
        &self,
        coordinator_node_id: NodeId,
        claim: &BuildClaim,
    ) -> Result<Option<BuildLease>, NodError> {
        let peer = self.peer(coordinator_node_id)?;
        Self::control_rpc("claim", self.client.send_build_claim(peer, claim)).await
    }
}
