//! Coordinator-facing application ports.

use async_trait::async_trait;

use nod_domain::errors::NodError;
use nod_domain::host::NodePeer;
use nod_protocol::messages::{
    DesiredStateAck, DesiredStateUpdate, LeaseAck, LeaseRenew, LeaseRevoke,
};

/// Signed control-plane operations sent by a coordinator worker to nodes.
#[async_trait]
pub trait CoordinatorControlPort: Send + Sync {
    /// Sends a signed desired-state update and returns the node acknowledgement.
    async fn send_desired_state(
        &self,
        peer: &NodePeer,
        update: &DesiredStateUpdate,
    ) -> Result<DesiredStateAck, NodError>;

    /// Sends a signed lease renewal and returns the node acknowledgement.
    async fn renew_lease(&self, peer: &NodePeer, renew: &LeaseRenew) -> Result<LeaseAck, NodError>;

    /// Sends a signed lease revocation and returns the node acknowledgement.
    async fn revoke_lease(
        &self,
        peer: &NodePeer,
        revoke: &LeaseRevoke,
    ) -> Result<LeaseAck, NodError>;
}
