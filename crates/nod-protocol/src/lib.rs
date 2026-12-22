//! nod node protocol crate (transport-neutral).
//!
//! I1 establishes the crate boundary and protocol version constants. The
//! versioned message types, framing, handshake and schemas land in I2.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Protocol name for the nod node-to-node control protocol.
pub const NODE_PROTOCOL_NAME: &str = "nod-node";

/// Current nod node protocol major version.
pub const NODE_PROTOCOL_VERSION: u32 = 1;

/// Supported protocol versions in negotiation preference order.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[u32] = &[NODE_PROTOCOL_VERSION];

/// Protocol version advertisement exchanged during a future handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProtocolVersion {
    /// Protocol family name (`nod-node`).
    pub name: String,
    /// Major protocol version.
    pub version: u32,
}

impl Default for ProtocolVersion {
    fn default() -> Self {
        Self {
            name: NODE_PROTOCOL_NAME.to_string(),
            version: NODE_PROTOCOL_VERSION,
        }
    }
}
