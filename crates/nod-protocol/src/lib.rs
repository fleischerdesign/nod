//! nod node protocol: transport-neutral canonical messages, handshake,
//! framing, semantics and schemas for the `nod-node/1` protocol.

pub mod codec;
pub mod error;
pub mod handshake;
pub mod messages;
pub mod schemas;
pub mod semantics;

pub use codec::{
    ProtocolVersion, NODE_PROTOCOL_NAME, NODE_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS,
};

/// Optional protocol feature advertising signed target-side pull permits.
pub const GIT_OPS_PERMIT_FEATURE: &str = "gitops-permit-v2";
/// Optional protocol feature advertising core/cache store-path distribution
/// (`store-path-v1`) messages.
pub const STORE_PATH_FEATURE: &str = "store-path-v1";
/// Optional protocol feature advertising distributed build-graph messages.
pub const BUILD_GRAPH_FEATURE: &str = "build-graph-v2";
/// Optional protocol feature advertising remote enrollment v1 messages.
pub const REMOTE_ENROLLMENT_FEATURE: &str = "remote-enrollment-v1";
/// Optional protocol feature advertising customer-held release authorization
/// documents attached to pull permits (`release-authorization-v1`).
pub const RELEASE_AUTHORIZATION_FEATURE: &str = "release-authorization-v1";
pub use error::{ProtocolErrorBody, ProtocolErrorKind, ProtocolFailure};
pub use messages::{decode_envelope, encode_envelope, Envelope, Message};
