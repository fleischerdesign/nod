//! Committed JSON Schema generators for every `nod-node/1` message type.

use schemars::schema_for;
use serde_json::Value;

use nod_domain::identity::{
    EnrollmentRequest, EnrollmentResponse, RevocationList, RotationStatement,
};
use nod_domain::permit::{GitOpsPermit, GitOpsPermitAck, PullArtifactSource};
use nod_domain::trust::{ApprovalAssertion, DelegationGrant, Principal};

use crate::codec::ProtocolVersion;
use crate::error::{ProtocolErrorBody, ProtocolErrorKind};
use crate::handshake::{HandshakeFinish, NodeHello, NodeHelloAck, SessionParameters};
use crate::messages::{
    ArtifactChunk, ArtifactChunkData, ArtifactManifest, ArtifactPull, ArtifactVerify,
    ArtifactVerifyResult, AuditAck, AuditForward, AuditRecord, BlobServe, BlobServeChunk,
    BuildCancel, BuildClaim, BuildLease, BuildLeaseAck, BuildProgress, BuildRequest, BuildResult,
    BuildStepResultAck, BuildStepResultMessage, CacheChunkData, CacheChunkEnd, CacheChunkRequest,
    CacheManifestRequest, CacheManifestResponse, CapabilitiesGet, CapabilitiesUpdate, ConfigUpdate,
    DesiredStateAck, DesiredStateUpdate, Envelope, EventMessage, EventSubscribe, EventUnsubscribe,
    HealthProbe, HealthResult, Heartbeat, LeaseAck, LeaseRenew, LeaseRevoke, Message,
    OperationAccepted, OperationCancel, OperationCancelled, OperationError, OperationProgress,
    OperationRequest, OperationResult, PolicyUpdate, Presence, StoreClosurePage,
    StoreClosurePageRequest, StorePathChunkData, StorePathChunkEnd, StorePathChunkRequest,
    StorePathManifestChunkPage, StorePathManifestHeader, StorePathManifestRequest,
    SubscriptionAccepted, SubscriptionClosed, TrustUpdate,
};

fn schema<T: schemars::JsonSchema>() -> Value {
    serde_json::to_value(schema_for!(T)).expect("protocol schema serializes")
}

/// Returns `(file_stem, schema)` for every protocol message and supporting type.
pub fn protocol_schemas() -> Vec<(&'static str, Value)> {
    vec![
        ("protocol_version", schema::<ProtocolVersion>()),
        ("envelope", schema::<Envelope>()),
        ("message", schema::<Message>()),
        ("node_hello", schema::<NodeHello>()),
        ("node_hello_ack", schema::<NodeHelloAck>()),
        ("handshake_finish", schema::<HandshakeFinish>()),
        ("session_parameters", schema::<SessionParameters>()),
        ("protocol_error_body", schema::<ProtocolErrorBody>()),
        ("protocol_error_kind", schema::<ProtocolErrorKind>()),
        ("capabilities_get", schema::<CapabilitiesGet>()),
        ("capabilities_update", schema::<CapabilitiesUpdate>()),
        ("heartbeat", schema::<Heartbeat>()),
        ("presence", schema::<Presence>()),
        ("config_update", schema::<ConfigUpdate>()),
        ("policy_update", schema::<PolicyUpdate>()),
        ("trust_update", schema::<TrustUpdate>()),
        ("enrollment_request", schema::<EnrollmentRequest>()),
        ("enrollment_response", schema::<EnrollmentResponse>()),
        ("key_rotation", schema::<RotationStatement>()),
        ("key_revocation", schema::<RevocationList>()),
        ("operation_request", schema::<OperationRequest>()),
        ("operation_accepted", schema::<OperationAccepted>()),
        ("operation_progress", schema::<OperationProgress>()),
        ("operation_result", schema::<OperationResult>()),
        ("operation_error", schema::<OperationError>()),
        ("operation_cancel", schema::<OperationCancel>()),
        ("operation_cancelled", schema::<OperationCancelled>()),
        ("event_subscribe", schema::<EventSubscribe>()),
        ("event", schema::<EventMessage>()),
        ("event_unsubscribe", schema::<EventUnsubscribe>()),
        ("subscription_accepted", schema::<SubscriptionAccepted>()),
        ("subscription_closed", schema::<SubscriptionClosed>()),
        ("artifact_manifest", schema::<ArtifactManifest>()),
        ("artifact_chunk", schema::<ArtifactChunk>()),
        ("artifact_pull", schema::<ArtifactPull>()),
        ("artifact_chunk_data", schema::<ArtifactChunkData>()),
        ("artifact_verify", schema::<ArtifactVerify>()),
        ("artifact_verify_result", schema::<ArtifactVerifyResult>()),
        ("blob_serve", schema::<BlobServe>()),
        ("blob_serve_chunk", schema::<BlobServeChunk>()),
        ("cache_manifest_request", schema::<CacheManifestRequest>()),
        ("cache_manifest_response", schema::<CacheManifestResponse>()),
        ("cache_chunk_request", schema::<CacheChunkRequest>()),
        ("cache_chunk_data", schema::<CacheChunkData>()),
        ("cache_chunk_end", schema::<CacheChunkEnd>()),
        (
            "store_closure_page_request",
            schema::<StoreClosurePageRequest>(),
        ),
        ("store_closure_page", schema::<StoreClosurePage>()),
        (
            "store_path_manifest_request",
            schema::<StorePathManifestRequest>(),
        ),
        (
            "store_path_manifest_header",
            schema::<StorePathManifestHeader>(),
        ),
        (
            "store_path_manifest_chunk_page",
            schema::<StorePathManifestChunkPage>(),
        ),
        (
            "store_path_chunk_request",
            schema::<StorePathChunkRequest>(),
        ),
        ("store_path_chunk_data", schema::<StorePathChunkData>()),
        ("store_path_chunk_end", schema::<StorePathChunkEnd>()),
        ("build_request", schema::<BuildRequest>()),
        ("build_result", schema::<BuildResult>()),
        ("build_lease", schema::<BuildLease>()),
        ("build_lease_ack", schema::<BuildLeaseAck>()),
        ("build_claim", schema::<BuildClaim>()),
        ("build_progress", schema::<BuildProgress>()),
        ("build_cancel", schema::<BuildCancel>()),
        ("build_step_result", schema::<BuildStepResultMessage>()),
        ("build_step_result_ack", schema::<BuildStepResultAck>()),
        ("audit_record", schema::<AuditRecord>()),
        ("audit_forward", schema::<AuditForward>()),
        ("audit_ack", schema::<AuditAck>()),
        ("desired_state_update", schema::<DesiredStateUpdate>()),
        ("desired_state_ack", schema::<DesiredStateAck>()),
        ("lease_renew", schema::<LeaseRenew>()),
        ("lease_revoke", schema::<LeaseRevoke>()),
        ("lease_ack", schema::<LeaseAck>()),
        ("health_probe", schema::<HealthProbe>()),
        ("health_result", schema::<HealthResult>()),
        ("gitops_permit", schema::<GitOpsPermit>()),
        ("gitops_permit_ack", schema::<GitOpsPermitAck>()),
        ("pull_artifact_source", schema::<PullArtifactSource>()),
        ("principal", schema::<Principal>()),
        ("delegation_grant", schema::<DelegationGrant>()),
        ("approval_assertion", schema::<ApprovalAssertion>()),
    ]
}
