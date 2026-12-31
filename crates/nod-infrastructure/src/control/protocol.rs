//! Shared JSON-RPC 2.0 protocol types, framing and error mapping (ADR-048).
//!
//! Messages are newline-delimited JSON over any `AsyncRead`/`AsyncWrite`.
//! Standard JSON-RPC error codes are used for parse, invalid request,
//! method-not-found, invalid-params and internal failures; every
//! application/control error uses `-32000` with an `ErrorBody` in `data`.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use nod_application::contract::{ApiError, ErrorBody};
use nod_domain::event::EventCursor;
use nod_domain::ports::daemon_control::DaemonControlError;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";
/// Control protocol version negotiated by `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum frame size in bytes (excluding the newline).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Standard JSON-RPC parse error code.
pub const PARSE_ERROR_CODE: i64 = -32700;
/// Standard JSON-RPC invalid request code.
pub const INVALID_REQUEST_CODE: i64 = -32600;
/// Standard JSON-RPC method-not-found code.
pub const METHOD_NOT_FOUND_CODE: i64 = -32601;
/// Standard JSON-RPC invalid params code.
pub const INVALID_PARAMS_CODE: i64 = -32602;
/// Standard JSON-RPC internal error code.
pub const INTERNAL_ERROR_CODE: i64 = -32603;
/// Application/control error code (ADR-047/ADR-048).
pub const APPLICATION_ERROR_CODE: i64 = -32000;

/// Methods advertised by `initialize` and accepted after the handshake.
pub const METHODS: &[&str] = &[
    "status",
    "events.read",
    "events.follow",
    "events.unsubscribe",
    "trigger",
    "pause",
    "resume",
    "reload",
    "drain",
    "ping",
    "auth.resolve",
    "agent.add",
    "agent.list",
    "agent.revoke",
    "agent.rotate",
    "approval.create",
    "approval.request",
    "approval.list",
    "approval.consume",
    "audit.record",
    "audit.list",
    "audit.verify",
    "audit.info",
    "capability.execute",
];

/// Methods that change daemon state and require matching peer credentials.
pub const MUTATING_METHODS: &[&str] = &[
    "trigger",
    "pause",
    "resume",
    "reload",
    "drain",
    "agent.add",
    "agent.list",
    "agent.revoke",
    "agent.rotate",
    "approval.request",
    "capability.execute",
];

/// Optional request authentication extension (never logged).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestAuth {
    /// Plaintext agent token supplied by CLI/MCP.
    #[serde(default)]
    pub agent_token: Option<String>,
}

/// Whether a method mutates daemon state and requires peer authorization.
pub fn is_mutating_method(method: &str) -> bool {
    MUTATING_METHODS.contains(&method)
}

/// A JSON-RPC request identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Integer identifier.
    Number(i64),
    /// String identifier.
    String(String),
    /// Null identifier (used for parse/invalid-request responses).
    Null,
}

impl RequestId {
    /// Whether the identifier is null.
    pub fn is_null(&self) -> bool {
        matches!(self, RequestId::Null)
    }
}

/// Handshake parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeParams {
    /// Negotiated protocol version; must be 1.
    pub protocol_version: u32,
    /// Client identity.
    pub client: ClientInfo,
}

/// Client name/version sent in the handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientInfo {
    /// Client name.
    pub name: String,
    /// Client version.
    pub version: String,
}

/// Handshake result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    /// Negotiated protocol version.
    pub protocol_version: u32,
    /// Server nod version.
    pub server_version: String,
    /// Daemon instance id.
    pub instance_id: String,
    /// Methods accepted after initialize.
    pub methods: Vec<String>,
}

/// Parameters for `events.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsReadParams {
    /// Read records after this cursor.
    #[serde(default)]
    pub after: Option<EventCursor>,
    /// Read the last N records (mutually exclusive with `after`).
    #[serde(default)]
    pub tail: Option<u32>,
    /// Maximum records to return (default 100, max 1000).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for `events.follow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsFollowParams {
    /// Replay records after this cursor before live events.
    #[serde(default)]
    pub after: Option<EventCursor>,
}

/// Parameters for `events.unsubscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsUnsubscribeParams {
    /// Subscription identifier returned by `events.follow`.
    pub subscription_id: String,
}

/// Parameters for `events.event` server notifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsEventNotification {
    /// Subscription identifier.
    pub subscription_id: String,
    /// Sequenced event record.
    pub record: nod_domain::event::EventRecord,
}

/// Parameters for `events.closed` server notifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsClosedNotification {
    /// Subscription identifier.
    pub subscription_id: String,
    /// Close reason (`lagged` or `shutdown`).
    pub reason: String,
}

/// One JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    /// Numeric error code.
    pub code: i64,
    /// Human-readable message.
    pub message: String,
    /// Optional structured data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Successful response wire object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuccessResponse {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Request id.
    pub id: RequestId,
    /// Result value.
    pub result: Value,
}

/// Error response wire object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Request id (or null when unknown).
    pub id: RequestId,
    /// Error object.
    pub error: RpcError,
}

/// Server notification wire object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcNotification {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Notification method.
    pub method: String,
    /// Notification parameters.
    pub params: Value,
}

/// Outgoing server message.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum OutgoingMessage {
    /// Successful response.
    Success(SuccessResponse),
    /// Error response.
    Error(ErrorResponse),
    /// Server notification.
    Notification(RpcNotification),
}

impl OutgoingMessage {
    /// Builds a success response.
    pub fn success(id: RequestId, result: Value) -> Self {
        OutgoingMessage::Success(SuccessResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result,
        })
    }

    /// Builds an error response.
    pub fn error(
        id: RequestId,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        OutgoingMessage::Error(ErrorResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            error: RpcError {
                code,
                message: message.into(),
                data,
            },
        })
    }

    /// Builds a notification.
    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        OutgoingMessage::Notification(RpcNotification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params,
        })
    }
}

/// Parsed incoming JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    /// A request expecting a response.
    Request(RpcRequest),
    /// A notification (no response expected).
    Notification(RpcNotification),
    /// A successful response.
    Success(SuccessResponse),
    /// An error response.
    Error(ErrorResponse),
}

/// Parsed request.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcRequest {
    /// Request identifier.
    pub id: RequestId,
    /// Method name.
    pub method: String,
    /// Parameters value (Null when omitted).
    pub params: Value,
    /// Optional authentication extension.
    pub auth: Option<RequestAuth>,
}

/// Why a line could not be parsed as a JSON-RPC message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseFailure {
    /// Malformed JSON or non-UTF-8 input.
    Parse(String),
    /// Valid JSON but not a valid request/response object.
    InvalidRequest {
        /// Extracted id when it was a valid id.
        id: Option<RequestId>,
        /// Human-readable reason.
        message: String,
    },
}

impl ParseFailure {
    /// Converts the failure into the standard JSON-RPC error response.
    pub fn into_error_response(self) -> ErrorResponse {
        match self {
            ParseFailure::Parse(detail) => ErrorResponse {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id: RequestId::Null,
                error: RpcError {
                    code: PARSE_ERROR_CODE,
                    message: format!("Parse error: {detail}"),
                    data: None,
                },
            },
            ParseFailure::InvalidRequest { id, message } => ErrorResponse {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id: id.unwrap_or(RequestId::Null),
                error: RpcError {
                    code: INVALID_REQUEST_CODE,
                    message: format!("Invalid Request: {message}"),
                    data: None,
                },
            },
        }
    }
}

/// Parses a request id from a JSON value.
pub fn parse_request_id(value: &Value) -> Option<RequestId> {
    match value {
        Value::Number(number) => number.as_i64().map(RequestId::Number),
        Value::String(text) => Some(RequestId::String(text.clone())),
        Value::Null => Some(RequestId::Null),
        _ => None,
    }
}

/// Parses one decoded JSON line into a message.
pub fn parse_message_line(line: &str) -> Result<IncomingMessage, ParseFailure> {
    let value: Value = serde_json::from_str(line)
        .map_err(|error| ParseFailure::Parse(format!("malformed JSON: {error}")))?;
    parse_message_value(value)
}

/// Parses a JSON value into a message.
pub fn parse_message_value(value: Value) -> Result<IncomingMessage, ParseFailure> {
    let Some(object) = value.as_object() else {
        return Err(ParseFailure::InvalidRequest {
            id: None,
            message: "message must be a JSON object".to_string(),
        });
    };

    let id = match object.get("id") {
        Some(value) => match parse_request_id(value) {
            Some(id) => Some(id),
            None => {
                return Err(ParseFailure::InvalidRequest {
                    id: None,
                    message: "id must be a number, string or null".to_string(),
                })
            }
        },
        None => None,
    };

    if object.contains_key("method") {
        if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Err(ParseFailure::InvalidRequest {
                id,
                message: "jsonrpc must be \"2.0\"".to_string(),
            });
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Err(ParseFailure::InvalidRequest {
                id,
                message: "method must be a string".to_string(),
            });
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        let auth = match object.get("auth") {
            Some(value) if !value.is_null() => Some(
                serde_json::from_value::<RequestAuth>(value.clone()).map_err(|error| {
                    ParseFailure::InvalidRequest {
                        id: id.clone(),
                        message: format!("invalid auth object: {error}"),
                    }
                })?,
            ),
            _ => None,
        };
        return match id {
            Some(id) => Ok(IncomingMessage::Request(RpcRequest {
                id,
                method: method.to_string(),
                params,
                auth,
            })),
            None => Ok(IncomingMessage::Notification(RpcNotification {
                jsonrpc: JSONRPC_VERSION.to_string(),
                method: method.to_string(),
                params,
            })),
        };
    }

    if object.contains_key("result") || object.contains_key("error") {
        let Some(id) = id else {
            return Err(ParseFailure::InvalidRequest {
                id: None,
                message: "response is missing id".to_string(),
            });
        };
        if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Err(ParseFailure::InvalidRequest {
                id: Some(id),
                message: "jsonrpc must be \"2.0\"".to_string(),
            });
        }
        if let Some(error) = object.get("error") {
            let error: RpcError = serde_json::from_value(error.clone()).map_err(|error| {
                ParseFailure::InvalidRequest {
                    id: Some(id.clone()),
                    message: format!("invalid error object: {error}"),
                }
            })?;
            return Ok(IncomingMessage::Error(ErrorResponse {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id,
                error,
            }));
        }
        return Ok(IncomingMessage::Success(SuccessResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: object.get("result").cloned().unwrap_or(Value::Null),
        }));
    }

    Err(ParseFailure::InvalidRequest {
        id,
        message: "message has neither method nor result/error".to_string(),
    })
}

/// Serializes a request line (without trailing newline).
pub fn encode_request(
    id: &RequestId,
    method: &str,
    params: &Value,
) -> Result<String, serde_json::Error> {
    encode_request_with_auth(id, method, params, None)
}

/// Serializes a request line with an optional auth extension.
pub fn encode_request_with_auth(
    id: &RequestId,
    method: &str,
    params: &Value,
    auth: Option<&RequestAuth>,
) -> Result<String, serde_json::Error> {
    #[derive(Serialize)]
    struct RequestWire<'a> {
        jsonrpc: &'a str,
        id: &'a RequestId,
        method: &'a str,
        params: &'a Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        auth: Option<&'a RequestAuth>,
    }
    serde_json::to_string(&RequestWire {
        jsonrpc: JSONRPC_VERSION,
        id,
        method,
        params,
        auth,
    })
}

/// Serializes an outgoing server message line (without trailing newline).
pub fn encode_message(message: &OutgoingMessage) -> Result<String, serde_json::Error> {
    serde_json::to_string(message)
}

/// Builds a `-32000` error object from an application error body.
pub fn application_rpc_error(body: ErrorBody) -> RpcError {
    let message = body.message.clone();
    let data = serde_json::to_value(&body).unwrap_or(Value::Null);
    RpcError {
        code: APPLICATION_ERROR_CODE,
        message,
        data: Some(data),
    }
}

/// Converts a daemon control error into a JSON-RPC error object.
pub fn control_error_rpc_error(error: DaemonControlError) -> RpcError {
    let api: ApiError = error.into();
    application_rpc_error(*api.body)
}

/// Reconstructs a typed daemon control error from a JSON-RPC error object.
pub fn daemon_error_from_rpc(error: RpcError) -> DaemonControlError {
    if error.code == APPLICATION_ERROR_CODE {
        if let Some(data) = error.data.clone() {
            if let Ok(body) = serde_json::from_value::<ErrorBody>(data) {
                return DaemonControlError::from(ApiError {
                    body: Box::new(body),
                });
            }
        }
        return DaemonControlError::ProtocolError(format!(
            "application error without an ErrorBody: {}",
            error.message
        ));
    }
    match error.code {
        PARSE_ERROR_CODE | INVALID_REQUEST_CODE | METHOD_NOT_FOUND_CODE | INVALID_PARAMS_CODE => {
            DaemonControlError::ProtocolError(format!("{} (code {})", error.message, error.code))
        }
        INTERNAL_ERROR_CODE => DaemonControlError::Internal(error.message),
        _ => DaemonControlError::ProtocolError(format!("{} (code {})", error.message, error.code)),
    }
}

/// One frame read from a newline-delimited stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// One line (without the trailing newline / carriage return).
    Line(Vec<u8>),
    /// The line exceeded the configured maximum; the connection should close.
    Oversized,
    /// End of stream.
    Eof,
}

/// Reads one newline-delimited frame without buffering beyond `max_bytes`.
pub async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Frame> {
    let mut buffer = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buffer.is_empty() {
                return Ok(Frame::Eof);
            }
            return Ok(Frame::Line(buffer));
        }
        if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
            if buffer.len() + position > max_bytes {
                return Ok(Frame::Oversized);
            }
            buffer.extend_from_slice(&available[..position]);
            reader.consume(position + 1);
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            return Ok(Frame::Line(buffer));
        }
        let available_len = available.len();
        if buffer.len() + available_len > max_bytes {
            return Ok(Frame::Oversized);
        }
        buffer.extend_from_slice(available);
        reader.consume(available_len);
    }
}

/// Writes one line followed by a newline and flushes the writer.
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

/// Encodes a notification payload for `events.event`.
pub fn event_notification(
    subscription_id: &str,
    record: nod_domain::event::EventRecord,
) -> OutgoingMessage {
    OutgoingMessage::notification(
        "events.event",
        json!({
            "subscription_id": subscription_id,
            "record": record,
        }),
    )
}

/// Encodes a notification payload for `events.closed`.
pub fn closed_notification(subscription_id: &str, reason: &str) -> OutgoingMessage {
    OutgoingMessage::notification(
        "events.closed",
        json!({
            "subscription_id": subscription_id,
            "reason": reason,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn parses_requests_notifications_and_responses() {
        let request =
            parse_message_line(r#"{"jsonrpc":"2.0","id":7,"method":"status","params":{}}"#)
                .unwrap();
        match request {
            IncomingMessage::Request(request) => {
                assert_eq!(request.id, RequestId::Number(7));
                assert_eq!(request.method, "status");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let notification =
            parse_message_line(r#"{"jsonrpc":"2.0","method":"events.event","params":{}}"#).unwrap();
        assert!(matches!(notification, IncomingMessage::Notification(_)));

        let success =
            parse_message_line(r#"{"jsonrpc":"2.0","id":"a","result":{"ok":true}}"#).unwrap();
        match success {
            IncomingMessage::Success(response) => {
                assert_eq!(response.id, RequestId::String("a".to_string()));
                assert_eq!(response.result, json!({"ok": true}));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn malformed_json_is_a_parse_error_with_null_id() {
        let failure = parse_message_line("{not json").unwrap_err();
        let response = failure.into_error_response();
        assert_eq!(response.id, RequestId::Null);
        assert_eq!(response.error.code, PARSE_ERROR_CODE);
    }

    #[test]
    fn invalid_request_and_error_codes_are_standard() {
        let failure =
            parse_message_line(r#"{"jsonrpc":"1.0","id":1,"method":"status"}"#).unwrap_err();
        let response = failure.into_error_response();
        assert_eq!(response.id, RequestId::Number(1));
        assert_eq!(response.error.code, INVALID_REQUEST_CODE);

        let app = control_error_rpc_error(DaemonControlError::Paused);
        assert_eq!(app.code, APPLICATION_ERROR_CODE);
        assert_eq!(app.data.as_ref().unwrap()["code"], "daemon.paused");
        assert_eq!(daemon_error_from_rpc(app), DaemonControlError::Paused);
    }

    #[test]
    fn control_error_round_trips_through_rpc_error_body() {
        let cases = vec![
            DaemonControlError::Paused,
            DaemonControlError::Draining,
            DaemonControlError::Starting,
            DaemonControlError::Busy("busy".into()),
            DaemonControlError::BusyActivity("sweep".into()),
            DaemonControlError::VersionMismatch("v".into()),
            DaemonControlError::ProtocolError("p".into()),
            DaemonControlError::CursorExpired {
                detail: "gone".into(),
                details: Some(json!({"earliest_cursor": "i:1"})),
            },
            DaemonControlError::SubscriptionLagged,
            DaemonControlError::Unauthorized("u".into()),
            DaemonControlError::InvalidToken("t".into()),
            DaemonControlError::OwnerMismatch("o".into()),
            DaemonControlError::ApprovalInvalid {
                detail: "a".into(),
                reason: "used".into(),
            },
            DaemonControlError::ApprovalRequired("a".into()),
            DaemonControlError::AuditUnavailable("a".into()),
            DaemonControlError::NotFound("n".into()),
            DaemonControlError::InvalidInput("i".into()),
            DaemonControlError::Config("c".into()),
            DaemonControlError::Unavailable("u".into()),
            DaemonControlError::Internal("i".into()),
        ];
        for error in cases {
            let rpc = control_error_rpc_error(error.clone());
            assert_eq!(rpc.code, APPLICATION_ERROR_CODE);
            assert!(rpc.data.is_some());
            let back = daemon_error_from_rpc(rpc);
            assert_eq!(back, error);
        }
    }

    #[tokio::test]
    async fn framing_reads_lines_and_rejects_oversized_frames() {
        let data = b"one\ntwo\r\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_frame(&mut reader, 16).await.unwrap(),
            Frame::Line(b"one".to_vec())
        );
        assert_eq!(
            read_frame(&mut reader, 16).await.unwrap(),
            Frame::Line(b"two".to_vec())
        );
        assert_eq!(read_frame(&mut reader, 16).await.unwrap(), Frame::Eof);

        let long = format!("{}\n", "x".repeat(32));
        let mut reader = BufReader::new(long.as_bytes());
        assert_eq!(read_frame(&mut reader, 16).await.unwrap(), Frame::Oversized);
    }

    #[tokio::test]
    async fn write_frame_appends_newline_and_flushes() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, "hello").await.unwrap();
        assert_eq!(buffer, b"hello\n");
    }
}
