//! Composite `build-graph-v1` protocol handler for nodes that combine a
//! builder worker with a coordinator (for example a self-scoped GitOps node).

use std::sync::Arc;

use async_trait::async_trait;

use nod_domain::build::error::BuildError;
use nod_domain::build::lease::BuildLease;
use nod_domain::build::message::{
    BuildCancel, BuildClaim, BuildLeaseAck, BuildProgress, BuildStepResultAck,
};
use nod_domain::build::model::BuildStepResult;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::ports::build::BuildProtocolHandlerPort;
use nod_domain::time::Timestamp;

/// Routes coordinator->builder messages to the builder handler and
/// builder->coordinator messages to the coordinator handler.
pub struct CompositeBuildProtocolHandler {
    builder: Option<Arc<dyn BuildProtocolHandlerPort>>,
    coordinator: Option<Arc<dyn BuildProtocolHandlerPort>>,
}

impl CompositeBuildProtocolHandler {
    /// Creates a composite handler from optional builder/coordinator handlers.
    pub fn new(
        builder: Option<Arc<dyn BuildProtocolHandlerPort>>,
        coordinator: Option<Arc<dyn BuildProtocolHandlerPort>>,
    ) -> Self {
        Self {
            builder,
            coordinator,
        }
    }

    fn builder(&self, action: &str) -> Result<&Arc<dyn BuildProtocolHandlerPort>, NodError> {
        self.builder.as_ref().ok_or_else(|| {
            NodError::build(BuildError::AdapterUnsupported(format!(
                "this node has no builder worker to handle {action}"
            )))
        })
    }

    fn coordinator(&self, action: &str) -> Result<&Arc<dyn BuildProtocolHandlerPort>, NodError> {
        self.coordinator.as_ref().ok_or_else(|| {
            NodError::build(BuildError::AdapterUnsupported(format!(
                "this node has no build coordinator to handle {action}"
            )))
        })
    }
}

#[async_trait]
impl BuildProtocolHandlerPort for CompositeBuildProtocolHandler {
    async fn handle_build_lease(
        &self,
        lease: BuildLease,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildLeaseAck, NodError> {
        self.builder("build_lease")?
            .handle_build_lease(lease, peer_node_id, now)
            .await
    }

    async fn handle_build_claim(
        &self,
        claim: BuildClaim,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<Option<BuildLease>, NodError> {
        self.coordinator("build_claim")?
            .handle_build_claim(claim, peer_node_id, now)
            .await
    }

    async fn handle_build_progress(
        &self,
        progress: BuildProgress,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.coordinator("build_progress")?
            .handle_build_progress(progress, peer_node_id, now)
            .await
    }

    async fn handle_build_cancel(
        &self,
        cancel: BuildCancel,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.builder("build_cancel")?
            .handle_build_cancel(cancel, peer_node_id, now)
            .await
    }

    async fn handle_build_step_result(
        &self,
        result: BuildStepResult,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildStepResultAck, NodError> {
        self.coordinator("build_step_result")?
            .handle_build_step_result(result, peer_node_id, now)
            .await
    }

    async fn handle_build_step_result_ack(
        &self,
        ack: BuildStepResultAck,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.builder("build_step_result_ack")?
            .handle_build_step_result_ack(ack, peer_node_id, now)
            .await
    }
}
