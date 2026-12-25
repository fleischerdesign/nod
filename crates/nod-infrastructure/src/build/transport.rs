//! Node-protocol/Iroh adapter for `BuildTransportPort`.

use std::collections::BTreeMap;
use std::sync::Arc;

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

/// Signed build-graph message transport over the existing node protocol.
pub struct NodeProtocolBuildTransport {
    client: Arc<IrohRemoteNodePort>,
    peers: BTreeMap<NodeId, NodePeer>,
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
        Ok(Self { client, peers })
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
        self.client.send_build_lease(peer, lease).await
    }

    async fn send_cancel(
        &self,
        builder_node_id: NodeId,
        cancel: &BuildCancel,
    ) -> Result<(), NodError> {
        let peer = self.peer(builder_node_id)?;
        self.client.send_build_cancel(peer, cancel).await
    }

    async fn send_progress(
        &self,
        peer_node_id: NodeId,
        progress: &BuildProgress,
    ) -> Result<(), NodError> {
        let peer = self.peer(peer_node_id)?;
        self.client.send_build_progress(peer, progress).await
    }

    async fn send_step_result(
        &self,
        coordinator_node_id: NodeId,
        result: &BuildStepResult,
    ) -> Result<BuildStepResultAck, NodError> {
        let peer = self.peer(coordinator_node_id)?;
        self.client.send_build_step_result(peer, result).await
    }

    async fn send_claim(
        &self,
        coordinator_node_id: NodeId,
        claim: &BuildClaim,
    ) -> Result<Option<BuildLease>, NodError> {
        let peer = self.peer(coordinator_node_id)?;
        self.client.send_build_claim(peer, claim).await
    }
}
