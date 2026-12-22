//! Deterministic canonical JSON encoding and strict decoding.
//!
//! Protocol messages and signed payloads use canonical JSON: UTF-8, object
//! keys sorted by UTF-8 byte order, no insignificant whitespace, decimal
//! integers only (no floats), and deterministic string escaping via the
//! standard JSON string encoder. Decoding rejects duplicate keys, non-integer
//! numbers, non-canonical byte sequences, and values over configurable limits.
//!
//! JSON was chosen over CBOR for I2 because the existing catalog contract,
//! MCP tooling, audit/state files and schema snapshots are JSON-native; a
//! strict canonical profile gives deterministic signing bytes without adding
//! another wire codec or dependency. CBOR remains an implementation detail
//! that could be negotiated as a protocol feature later.

use std::collections::BTreeSet;
use std::fmt;

use serde::de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Number, Value};
use thiserror::Error;

/// Default maximum encoded payload size.
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Default maximum JSON nesting depth.
pub const DEFAULT_MAX_DEPTH: usize = 32;
/// Default maximum string length (artifact chunks use bounded base64 strings).
pub const DEFAULT_MAX_STRING_LEN: usize = 2 * 1024 * 1024;
/// Default maximum array/object entry count.
pub const DEFAULT_MAX_COLLECTION_LEN: usize = 4096;

/// Strict decoding limits for canonical JSON values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonLimits {
    /// Maximum encoded byte length.
    pub max_bytes: usize,
    /// Maximum nesting depth.
    pub max_depth: usize,
    /// Maximum string length in bytes.
    pub max_string_len: usize,
    /// Maximum array or object entry count.
    pub max_collection_len: usize,
}

impl Default for JsonLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_string_len: DEFAULT_MAX_STRING_LEN,
            max_collection_len: DEFAULT_MAX_COLLECTION_LEN,
        }
    }
}

/// Errors produced by canonical encoding or strict decoding.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CanonicalError {
    /// The value could not be serialized or parsed as JSON.
    #[error("invalid JSON: {0}")]
    InvalidJson(String),
    /// The input contains a non-integer JSON number.
    #[error("non-integer JSON numbers are not allowed")]
    NonIntegerNumber,
    /// An object contains a duplicate key.
    #[error("duplicate JSON object key `{0}`")]
    DuplicateKey(String),
    /// The input bytes are not in canonical form.
    #[error("JSON payload is not in canonical form")]
    NonCanonical,
    /// The payload exceeds the configured byte limit.
    #[error("JSON payload exceeds the {limit} byte limit")]
    TooLarge {
        /// Configured limit.
        limit: usize,
    },
    /// Nesting exceeds the configured depth limit.
    #[error("JSON nesting exceeds the depth limit of {limit}")]
    TooDeep {
        /// Configured limit.
        limit: usize,
    },
    /// A string exceeds the configured length limit.
    #[error("JSON string exceeds the length limit of {limit} bytes")]
    StringTooLong {
        /// Configured limit.
        limit: usize,
    },
    /// A collection exceeds the configured entry limit.
    #[error("JSON collection exceeds the limit of {limit} entries")]
    CollectionTooLong {
        /// Configured limit.
        limit: usize,
    },
}

/// Encodes `value` as canonical JSON bytes without applying size limits.
pub fn canonical_json<T: Serialize>(value: &T) -> Result<Vec<u8>, CanonicalError> {
    let value = serde_json::to_value(value)
        .map_err(|error| CanonicalError::InvalidJson(error.to_string()))?;
    canonicalize_value(&value)
}

/// Encodes `value` as canonical JSON after removing top-level fields.
///
/// Signed messages use this to sign/verify exactly the wire payload without
/// their signature fields, keeping the signed bytes deterministic.
pub fn canonical_json_without_fields<T: Serialize>(
    value: &T,
    excluded_fields: &[&str],
) -> Result<Vec<u8>, CanonicalError> {
    let mut value = serde_json::to_value(value)
        .map_err(|error| CanonicalError::InvalidJson(error.to_string()))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| CanonicalError::InvalidJson("signed payload must be an object".into()))?;
    for field in excluded_fields {
        object.remove(*field);
    }
    canonicalize_value(&value)
}

/// Encodes a JSON value as canonical JSON bytes without applying size limits.
pub fn canonicalize_value(value: &Value) -> Result<Vec<u8>, CanonicalError> {
    let mut out = Vec::new();
    write_value(value, &mut out)?;
    Ok(out)
}

fn write_value(value: &Value, out: &mut Vec<u8>) -> Result<(), CanonicalError> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(number) => write_number(number, out)?,
        Value::String(text) => write_string(text, out)?,
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_value(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
            out.push(b'{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_string(key, out)?;
                out.push(b':');
                write_value(item, out)?;
            }
            out.push(b'}');
        }
    }
    Ok(())
}

fn write_number(number: &Number, out: &mut Vec<u8>) -> Result<(), CanonicalError> {
    if let Some(value) = number.as_i64() {
        out.extend_from_slice(value.to_string().as_bytes());
        Ok(())
    } else if let Some(value) = number.as_u64() {
        out.extend_from_slice(value.to_string().as_bytes());
        Ok(())
    } else {
        Err(CanonicalError::NonIntegerNumber)
    }
}

fn write_string(text: &str, out: &mut Vec<u8>) -> Result<(), CanonicalError> {
    let encoded = serde_json::to_string(text)
        .map_err(|error| CanonicalError::InvalidJson(error.to_string()))?;
    out.extend_from_slice(encoded.as_bytes());
    Ok(())
}

/// Parses canonical JSON bytes and enforces strict syntax and size limits.
///
/// The input must already be canonical: re-encoding the parsed value must
/// produce exactly the input bytes.
pub fn parse_canonical_json(bytes: &[u8], limits: &JsonLimits) -> Result<Value, CanonicalError> {
    if bytes.len() > limits.max_bytes {
        return Err(CanonicalError::TooLarge {
            limit: limits.max_bytes,
        });
    }
    let strict: StrictValue = serde_json::from_slice(bytes)
        .map_err(|error| CanonicalError::InvalidJson(error.to_string()))?;
    let value = strict.0;
    check_limits(&value, limits, 0)?;
    let canonical = canonicalize_value(&value)?;
    if canonical != bytes {
        return Err(CanonicalError::NonCanonical);
    }
    Ok(value)
}

/// Decodes a canonical JSON payload into `T`.
pub fn decode_canonical<T: DeserializeOwned>(
    bytes: &[u8],
    limits: &JsonLimits,
) -> Result<T, CanonicalError> {
    let value = parse_canonical_json(bytes, limits)?;
    serde_json::from_value(value).map_err(|error| CanonicalError::InvalidJson(error.to_string()))
}

fn check_limits(value: &Value, limits: &JsonLimits, depth: usize) -> Result<(), CanonicalError> {
    if depth > limits.max_depth {
        return Err(CanonicalError::TooDeep {
            limit: limits.max_depth,
        });
    }
    match value {
        Value::String(text) => {
            if text.len() > limits.max_string_len {
                return Err(CanonicalError::StringTooLong {
                    limit: limits.max_string_len,
                });
            }
        }
        Value::Array(items) => {
            if items.len() > limits.max_collection_len {
                return Err(CanonicalError::CollectionTooLong {
                    limit: limits.max_collection_len,
                });
            }
            for item in items {
                check_limits(item, limits, depth + 1)?;
            }
        }
        Value::Object(map) => {
            if map.len() > limits.max_collection_len {
                return Err(CanonicalError::CollectionTooLong {
                    limit: limits.max_collection_len,
                });
            }
            for (key, item) in map {
                if key.len() > limits.max_string_len {
                    return Err(CanonicalError::StringTooLong {
                        limit: limits.max_string_len,
                    });
                }
                check_limits(item, limits, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// A JSON value deserialized with duplicate-key and float rejection.
struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = StrictValue;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a canonical JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Number(Number::from(value))))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Number(Number::from(value))))
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom("non-integer JSON numbers are not allowed"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::String(value.to_string())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::String(value)))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Null))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Null))
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        StrictValue::deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<StrictValue>()? {
            items.push(item.0);
        }
        Ok(StrictValue(Value::Array(items)))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut keys = BTreeSet::new();
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key.clone()) {
                return Err(de::Error::custom(format!(
                    "duplicate JSON object key `{key}`"
                )));
            }
            let value = map.next_value::<StrictValue>()?;
            out.insert(key, value.0);
        }
        Ok(StrictValue(Value::Object(out)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        b: u32,
        a: String,
        c: Vec<i64>,
    }

    #[test]
    fn canonical_json_sorts_keys_and_has_no_whitespace() {
        let value = Sample {
            b: 2,
            a: "hello".to_string(),
            c: vec![-1, 0, 3],
        };
        let bytes = canonical_json(&value).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            r#"{"a":"hello","b":2,"c":[-1,0,3]}"#
        );
        let parsed: Sample =
            decode_canonical(&canonical_json(&value).unwrap(), &JsonLimits::default()).unwrap();
        assert_eq!(parsed, value);
    }

    #[test]
    fn non_canonical_json_is_rejected() {
        for input in [
            br#"{"b":2, "a":"hello","c":[]}"#.as_slice(),
            br#"{"b":2,"a":"hello","c":[]}
"#
            .as_slice(),
            br#"{"b": 2,"a":"hello","c":[]}"#.as_slice(),
            br#"{"a":"hello","b":2,"c":[],"a":"again"}"#.as_slice(),
            br#"{"a":"hello","b":2.0,"c":[]}"#.as_slice(),
            br#"{"a":"hello","b":-0,"c":[]}"#.as_slice(),
        ] {
            let error = parse_canonical_json(input, &JsonLimits::default()).unwrap_err();
            assert!(
                matches!(
                    error,
                    CanonicalError::NonCanonical
                        | CanonicalError::InvalidJson(_)
                        | CanonicalError::NonIntegerNumber
                ),
                "unexpected error for {:?}: {error:?}",
                String::from_utf8_lossy(input)
            );
        }
    }

    #[test]
    fn duplicate_keys_are_rejected_before_they_can_be_overwritten() {
        let error = parse_canonical_json(br#"{"a":1,"a":2}"#, &JsonLimits::default()).unwrap_err();
        assert!(matches!(error, CanonicalError::InvalidJson(_)));
    }

    #[test]
    fn limits_reject_oversized_values() {
        let limits = JsonLimits {
            max_bytes: 64,
            max_depth: 2,
            max_string_len: 4,
            max_collection_len: 2,
        };
        assert!(matches!(
            parse_canonical_json(br#""too-long""#, &limits).unwrap_err(),
            CanonicalError::StringTooLong { .. }
        ));
        assert!(matches!(
            parse_canonical_json(br#"[1,2,3]"#, &limits).unwrap_err(),
            CanonicalError::CollectionTooLong { .. }
        ));
        assert!(matches!(
            parse_canonical_json(br#"{"a":{"b":{"c":1}}}"#, &limits).unwrap_err(),
            CanonicalError::TooDeep { .. }
        ));
        let bytes = vec![b'1'; 100];
        assert!(matches!(
            parse_canonical_json(&bytes, &limits).unwrap_err(),
            CanonicalError::TooLarge { .. }
        ));
    }

    #[test]
    fn invalid_utf8_and_trailing_data_are_rejected() {
        assert!(matches!(
            parse_canonical_json(&[0xff, 0xfe], &JsonLimits::default()).unwrap_err(),
            CanonicalError::InvalidJson(_)
        ));
        assert!(matches!(
            parse_canonical_json(b"{} trailing", &JsonLimits::default()).unwrap_err(),
            CanonicalError::InvalidJson(_)
        ));
    }
}
