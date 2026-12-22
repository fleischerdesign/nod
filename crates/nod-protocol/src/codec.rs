//! Length-prefixed canonical-JSON framing and protocol constants.

use serde::de::DeserializeOwned;
use serde::Serialize;

use nod_domain::canonical::{canonical_json, decode_canonical, JsonLimits};

use crate::error::ProtocolFailure;

/// Protocol family name.
pub const NODE_PROTOCOL_NAME: &str = "nod-node";
/// Current protocol major version.
pub const NODE_PROTOCOL_VERSION: u32 = 1;
/// Supported protocol versions in negotiation preference order.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[u32] = &[NODE_PROTOCOL_VERSION];
/// Frame length prefix width in bytes (big-endian u32).
pub const FRAME_LENGTH_BYTES: usize = 4;
/// Maximum protocol frame payload size in bytes.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Default strict limits for protocol messages.
pub const PROTOCOL_JSON_LIMITS: JsonLimits = JsonLimits {
    max_bytes: MAX_FRAME_BYTES,
    max_depth: 32,
    max_string_len: 2 * 1024 * 1024,
    max_collection_len: 4096,
};

/// Protocol version advertisement exchanged during a handshake.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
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

/// Encodes a message as one length-prefixed canonical JSON frame.
pub fn encode_frame<T: Serialize>(message: &T) -> Result<Vec<u8>, ProtocolFailure> {
    let payload = canonical_json(message)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolFailure::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
        });
    }
    let mut frame = Vec::with_capacity(FRAME_LENGTH_BYTES + payload.len());
    let len = u32::try_from(payload.len()).map_err(|_| ProtocolFailure::FrameTooLarge {
        limit: MAX_FRAME_BYTES,
    })?;
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Encodes a message as raw canonical JSON bytes without a length prefix.
pub fn encode_payload<T: Serialize>(message: &T) -> Result<Vec<u8>, ProtocolFailure> {
    let payload = canonical_json(message)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolFailure::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
        });
    }
    Ok(payload)
}

/// Decodes one canonical JSON payload with strict limits.
pub fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ProtocolFailure> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolFailure::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
        });
    }
    decode_canonical(payload, &PROTOCOL_JSON_LIMITS).map_err(ProtocolFailure::from)
}

/// Decodes the first length-prefixed frame from `bytes`, returning the value
/// and the number of consumed bytes.
pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<(T, usize), ProtocolFailure> {
    if bytes.len() < FRAME_LENGTH_BYTES {
        return Err(ProtocolFailure::InvalidFrame(
            "truncated length prefix".into(),
        ));
    }
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if len == 0 {
        return Err(ProtocolFailure::InvalidFrame("empty frame".into()));
    }
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolFailure::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
        });
    }
    let end = FRAME_LENGTH_BYTES + len;
    if bytes.len() < end {
        return Err(ProtocolFailure::InvalidFrame(format!(
            "truncated frame: expected {len} payload bytes, got {}",
            bytes.len() - FRAME_LENGTH_BYTES
        )));
    }
    let value = decode_payload(&bytes[FRAME_LENGTH_BYTES..end])?;
    Ok((value, end))
}

/// Decodes exactly one frame, rejecting trailing bytes.
pub fn decode_single_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtocolFailure> {
    let (value, consumed) = decode_frame(bytes)?;
    if consumed != bytes.len() {
        return Err(ProtocolFailure::InvalidFrame(
            "trailing bytes after frame".into(),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        b: u32,
        a: String,
    }

    #[test]
    fn frames_round_trip_and_are_deterministic() {
        let value = Sample {
            b: 7,
            a: "hello".into(),
        };
        let frame = encode_frame(&value).unwrap();
        let encoded = encode_frame(&value).unwrap();
        assert_eq!(frame, encoded);
        assert_eq!(&frame[..4], &(frame.len() as u32 - 4).to_be_bytes());
        let (decoded, consumed): (Sample, usize) = decode_frame(&frame).unwrap();
        assert_eq!(decoded, value);
        assert_eq!(consumed, frame.len());
        assert_eq!(decode_single_frame::<Sample>(&frame).unwrap(), value);
    }

    #[test]
    fn truncated_oversized_and_trailing_frames_are_rejected() {
        let value = Sample {
            b: 1,
            a: "x".into(),
        };
        let frame = encode_frame(&value).unwrap();
        assert!(matches!(
            decode_frame::<Sample>(&frame[..3]),
            Err(ProtocolFailure::InvalidFrame(_))
        ));
        assert!(matches!(
            decode_frame::<Sample>(&frame[..frame.len() - 1]),
            Err(ProtocolFailure::InvalidFrame(_))
        ));
        let mut oversized = vec![0u8; 4];
        oversized.copy_from_slice(&(MAX_FRAME_BYTES as u32 + 1).to_be_bytes());
        assert!(matches!(
            decode_frame::<Sample>(&oversized),
            Err(ProtocolFailure::FrameTooLarge { .. })
        ));
        let mut trailing = frame.clone();
        trailing.push(0);
        assert!(matches!(
            decode_single_frame::<Sample>(&trailing),
            Err(ProtocolFailure::InvalidFrame(_))
        ));
        let mut zero = vec![0u8; 4];
        zero.copy_from_slice(&0u32.to_be_bytes());
        assert!(matches!(
            decode_frame::<Sample>(&zero),
            Err(ProtocolFailure::InvalidFrame(_))
        ));
    }

    #[test]
    fn non_canonical_payload_is_rejected() {
        let payload = br#"{"b":1, "a":"x"}"#;
        let mut frame = Vec::new();
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        assert!(matches!(
            decode_frame::<Sample>(&frame),
            Err(ProtocolFailure::Canonical(_))
        ));
    }

    #[test]
    fn multiple_frames_can_be_split_by_consumed_length() {
        let first = encode_frame(&Sample {
            b: 1,
            a: "one".into(),
        })
        .unwrap();
        let second = encode_frame(&Sample {
            b: 2,
            a: "two".into(),
        })
        .unwrap();
        let mut stream = first.clone();
        stream.extend_from_slice(&second);
        let (one, consumed): (Sample, usize) = decode_frame(&stream).unwrap();
        assert_eq!(one.b, 1);
        let (two, consumed2): (Sample, usize) = decode_frame(&stream[consumed..]).unwrap();
        assert_eq!(two.b, 2);
        assert_eq!(consumed + consumed2, stream.len());
    }
}
