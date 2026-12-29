//! Local Unix-domain-socket JSON-RPC 2.0 control server (ADR-048).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader, WriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::daemon::{EventSubscription, FollowCloseReason, FollowItem, RuntimeHandle};
use nod_application::contract::ApiError;
use nod_domain::actor::Actor;
use nod_domain::capability::NodeCapabilityId;
use nod_domain::errors::NodError;
use nod_domain::ports::capability_executor::CapabilityRequest;
use nod_domain::ports::daemon_control::DaemonControlError;
use nod_domain::trust::Principal;
use nod_infrastructure::control::auth::{authorize_method, current_uid, peer_uid};
use nod_infrastructure::control::protocol::{
    closed_notification, control_error_rpc_error, encode_message, event_notification, read_frame,
    write_frame, ErrorResponse, EventsFollowParams, EventsReadParams, EventsUnsubscribeParams,
    IncomingMessage, InitializeParams, InitializeResult, OutgoingMessage, ParseFailure, RequestId,
    RpcRequest, INVALID_PARAMS_CODE, INVALID_REQUEST_CODE, JSONRPC_VERSION, MAX_FRAME_BYTES,
    METHODS, METHOD_NOT_FOUND_CODE, PROTOCOL_VERSION,
};

/// One bound local control server.
pub struct DaemonServer {
    socket_path: PathBuf,
    shutdown: watch::Sender<bool>,
    join: JoinHandle<()>,
}

impl DaemonServer {
    /// Binds the socket (removing a stale socket, refusing a live one) and
    /// starts accepting control connections.
    pub async fn bind(
        socket_path: impl AsRef<Path>,
        handle: RuntimeHandle,
    ) -> Result<Self, NodError> {
        let socket_path = socket_path.as_ref().to_path_buf();
        prepare_socket_path(&socket_path).await?;
        let listener = UnixListener::bind(&socket_path).map_err(|error| {
            NodError::config(format!(
                "cannot bind daemon socket {}: {error}",
                socket_path.display()
            ))
        })?;
        set_socket_mode(&socket_path, 0o660)?;
        let (shutdown, shutdown_rx) = watch::channel(false);
        let join = tokio::spawn(accept_loop(listener, handle, shutdown_rx));
        Ok(Self {
            socket_path,
            shutdown,
            join,
        })
    }

    /// Path of the bound socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stops accepting connections, closes active connections (emitting
    /// `events.closed` with reason `shutdown` for active follows), waits for
    /// queued responses to flush, and removes the socket file.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.join.await;
        match std::fs::remove_file(&self.socket_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                path = %self.socket_path.display(),
                %error,
                "cannot remove daemon socket"
            ),
        }
    }
}

async fn prepare_socket_path(path: &Path) -> Result<(), NodError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| {
                NodError::config(format!(
                    "cannot create daemon socket directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
    }
    if path.exists() {
        match UnixStream::connect(path).await {
            Ok(_) => {
                return Err(NodError::config(format!(
                    "daemon socket {} is already served by a live daemon",
                    path.display()
                )))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                std::fs::remove_file(path).map_err(|error| {
                    NodError::config(format!(
                        "cannot remove stale daemon socket {}: {error}",
                        path.display()
                    ))
                })?;
            }
            Err(error) => {
                return Err(NodError::config(format!(
                    "cannot probe existing daemon socket {}: {error}",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

fn set_socket_mode(path: &Path, mode: u32) -> Result<(), NodError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|error| {
            NodError::config(format!(
                "cannot set permissions on daemon socket {}: {error}",
                path.display()
            ))
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

async fn accept_loop(
    listener: UnixListener,
    handle: RuntimeHandle,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _addr)) => {
                    let conn_handle = handle.clone();
                    let conn_shutdown = shutdown.clone();
                    connections.spawn(async move {
                        if let Err(error) = handle_connection(stream, conn_handle, conn_shutdown).await {
                            tracing::debug!(%error, "control connection ended");
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "control accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            },
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::debug!(%error, "control connection task failed");
                }
            }
        }
    }
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            tracing::debug!(%error, "control connection task failed");
        }
    }
}

struct Outgoing {
    line: String,
    ack: Option<oneshot::Sender<()>>,
}

async fn writer_loop(
    mut writer: WriteHalf<UnixStream>,
    mut receiver: mpsc::UnboundedReceiver<Outgoing>,
) {
    while let Some(outgoing) = receiver.recv().await {
        if let Err(error) = write_frame(&mut writer, &outgoing.line).await {
            tracing::debug!(%error, "control response write failed");
            break;
        }
        if let Some(ack) = outgoing.ack {
            let _ = ack.send(());
        }
    }
    let _ = writer.shutdown().await;
}

#[derive(Debug)]
enum StopReason {
    Unsubscribe,
    Shutdown,
}

struct SubscriptionEntry {
    stop: Option<oneshot::Sender<StopReason>>,
    join: JoinHandle<()>,
}

async fn handle_connection(
    stream: UnixStream,
    handle: RuntimeHandle,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), NodError> {
    let peer = peer_uid(&stream);
    let peer_actor = nod_infrastructure::identity::peer_actor(peer);
    tracing::debug!(
        peer_uid = ?peer,
        peer_user = ?peer_actor.as_ref().map(|actor| actor.user.as_str()),
        "control connection opened"
    );
    let daemon_uid = current_uid();
    let (read_half, write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let (writer_tx, writer_rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(writer_loop(write_half, writer_rx));
    let mut initialized = false;
    let mut subscriptions: HashMap<String, SubscriptionEntry> = HashMap::new();

    loop {
        let frame = tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            frame = read_frame(&mut reader, MAX_FRAME_BYTES) => frame,
        };

        match frame {
            Ok(nod_infrastructure::control::protocol::Frame::Eof) => break,
            Ok(nod_infrastructure::control::protocol::Frame::Oversized) => {
                let (ack_tx, ack_rx) = oneshot::channel();
                let message = OutgoingMessage::error(
                    RequestId::Null,
                    INVALID_REQUEST_CODE,
                    format!("frame exceeds maximum size of {MAX_FRAME_BYTES} bytes"),
                    None,
                );
                if send_message(&writer_tx, message, Some(ack_tx)) {
                    let _ = ack_rx.await;
                }
                break;
            }
            Ok(nod_infrastructure::control::protocol::Frame::Line(bytes)) => {
                let parsed = match String::from_utf8(bytes) {
                    Ok(line) => nod_infrastructure::control::protocol::parse_message_line(&line),
                    Err(error) => Err(ParseFailure::Parse(format!("invalid UTF-8: {error}"))),
                };
                let message = match parsed {
                    Ok(message) => message,
                    Err(failure) => {
                        let response = failure.into_error_response();
                        send_message(&writer_tx, OutgoingMessage::Error(response), None);
                        continue;
                    }
                };
                let request = match message {
                    IncomingMessage::Request(request) => request,
                    IncomingMessage::Notification(_) => continue,
                    IncomingMessage::Success(_) | IncomingMessage::Error(_) => continue,
                };
                let base_actor = base_peer_actor(peer, peer_actor.as_ref());
                let token = request
                    .auth
                    .as_ref()
                    .and_then(|auth| auth.agent_token.as_deref());
                let resolved_actor = match handle.resolve_actor(&base_actor, token).await {
                    Ok(actor) => actor,
                    Err(error) => {
                        send_message(
                            &writer_tx,
                            request_error_response(&request.id, RequestError::Application(error)),
                            None,
                        );
                        continue;
                    }
                };
                let outcome = dispatch_request(
                    &request,
                    &mut initialized,
                    &handle,
                    peer,
                    daemon_uid,
                    &resolved_actor,
                    &mut subscriptions,
                )
                .await;
                match outcome {
                    Ok(outcome) => {
                        if let Some(subscription) = outcome.follow {
                            send_message(
                                &writer_tx,
                                OutgoingMessage::success(request.id, outcome.result),
                                None,
                            );
                            spawn_subscription(subscription, writer_tx.clone(), &mut subscriptions);
                        } else if outcome.flush_before_reply {
                            let (ack_tx, ack_rx) = oneshot::channel();
                            if send_message(
                                &writer_tx,
                                OutgoingMessage::success(request.id, outcome.result),
                                Some(ack_tx),
                            ) {
                                let _ = ack_rx.await;
                            }
                        } else {
                            send_message(
                                &writer_tx,
                                OutgoingMessage::success(request.id, outcome.result),
                                None,
                            );
                        }
                    }
                    Err(error) => {
                        send_message(&writer_tx, request_error_response(&request.id, error), None);
                    }
                }
            }
            Err(error) => {
                tracing::debug!(%error, "control read failed");
                break;
            }
        }
    }

    for (_, mut entry) in subscriptions.drain() {
        if let Some(stop) = entry.stop.take() {
            let _ = stop.send(StopReason::Shutdown);
        }
        let _ = entry.join.await;
    }
    drop(writer_tx);
    let _ = writer_task.await;
    Ok(())
}

fn base_peer_actor(peer: Option<u32>, peer_actor: Option<&Actor>) -> Actor {
    peer_actor.cloned().unwrap_or_else(|| match peer {
        Some(uid) => Actor {
            uid,
            user: uid.to_string(),
            groups: Vec::new(),
            agent: None,
        },
        None => Actor::unknown(),
    })
}

fn request_error_response(id: &RequestId, error: RequestError) -> OutgoingMessage {
    match error {
        RequestError::InvalidParams(message) => OutgoingMessage::error(
            id.clone(),
            INVALID_PARAMS_CODE,
            format!("Invalid params: {message}"),
            None,
        ),
        RequestError::MethodNotFound(method) => OutgoingMessage::error(
            id.clone(),
            METHOD_NOT_FOUND_CODE,
            format!("Method not found: {method}"),
            None,
        ),
        RequestError::Internal(message) => OutgoingMessage::error(
            id.clone(),
            nod_infrastructure::control::protocol::INTERNAL_ERROR_CODE,
            message,
            None,
        ),
        RequestError::Application(error) => OutgoingMessage::Error(ErrorResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: id.clone(),
            error: control_error_rpc_error(error),
        }),
    }
}

fn send_message(
    sender: &mpsc::UnboundedSender<Outgoing>,
    message: OutgoingMessage,
    ack: Option<oneshot::Sender<()>>,
) -> bool {
    match encode_message(&message) {
        Ok(line) => sender.send(Outgoing { line, ack }).is_ok(),
        Err(error) => {
            tracing::error!(%error, "cannot encode control response");
            false
        }
    }
}

fn spawn_subscription(
    subscription: EventSubscription,
    writer: mpsc::UnboundedSender<Outgoing>,
    subscriptions: &mut HashMap<String, SubscriptionEntry>,
) {
    let id = subscription.subscription_id.clone();
    let mut receiver = subscription.receiver;
    let (stop_tx, mut stop_rx) = oneshot::channel();
    let task_id = id.clone();
    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                stop = &mut stop_rx => {
                    let reason = stop.unwrap_or(StopReason::Unsubscribe);
                    if matches!(reason, StopReason::Shutdown) {
                        let _ = send_message(
                            &writer,
                            closed_notification(&task_id, "shutdown"),
                            None,
                        );
                    }
                    break;
                }
                item = receiver.recv() => match item {
                    Some(FollowItem::Event(record)) => {
                        if !send_message(&writer, event_notification(&task_id, record), None) {
                            break;
                        }
                    }
                    Some(FollowItem::Closed(reason)) => {
                        let reason = match reason {
                            FollowCloseReason::Lagged => "lagged",
                            FollowCloseReason::Shutdown => "shutdown",
                        };
                        let _ = send_message(
                            &writer,
                            closed_notification(&task_id, reason),
                            None,
                        );
                        break;
                    }
                    None => {
                        let _ = send_message(
                            &writer,
                            closed_notification(&task_id, "shutdown"),
                            None,
                        );
                        break;
                    }
                }
            }
        }
    });
    subscriptions.insert(
        id,
        SubscriptionEntry {
            stop: Some(stop_tx),
            join,
        },
    );
}

struct DispatchOutcome {
    result: Value,
    follow: Option<EventSubscription>,
    flush_before_reply: bool,
}

impl DispatchOutcome {
    fn value(result: Value) -> Self {
        Self {
            result,
            follow: None,
            flush_before_reply: false,
        }
    }
}

enum RequestError {
    InvalidParams(String),
    MethodNotFound(String),
    Internal(String),
    Application(DaemonControlError),
}

async fn record_admin_audit(
    handle: &RuntimeHandle,
    actor: &Actor,
    operation: nod_domain::audit::AuditOperation,
    detail: String,
) -> Result<(), RequestError> {
    handle
        .audit_admin(actor, operation, detail)
        .await
        .map_err(RequestError::Application)
}

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RequestError> {
    let params = if params.is_null() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        params
    };
    serde_json::from_value(params).map_err(|error| RequestError::InvalidParams(error.to_string()))
}

fn ensure_no_params(params: Value) -> Result<(), RequestError> {
    if params.is_null() || params.as_object().is_some_and(|object| object.is_empty()) {
        Ok(())
    } else {
        Err(RequestError::InvalidParams(
            "this method takes no parameters".to_string(),
        ))
    }
}

fn serialize_result<T: serde::Serialize>(value: T) -> Result<Value, RequestError> {
    serde_json::to_value(value)
        .map_err(|error| RequestError::Internal(format!("cannot serialize result: {error}")))
}

async fn dispatch_request(
    request: &RpcRequest,
    initialized: &mut bool,
    handle: &RuntimeHandle,
    peer_uid: Option<u32>,
    daemon_uid: u32,
    actor: &Actor,
    subscriptions: &mut HashMap<String, SubscriptionEntry>,
) -> Result<DispatchOutcome, RequestError> {
    if request.method == "initialize" {
        if *initialized {
            return Err(RequestError::Application(
                DaemonControlError::ProtocolError("connection is already initialized".to_string()),
            ));
        }
        let params: InitializeParams = parse_params(request.params.clone())?;
        if params.protocol_version != PROTOCOL_VERSION {
            return Err(RequestError::Application(
                DaemonControlError::VersionMismatch(format!(
                    "unsupported protocol version {}; expected {PROTOCOL_VERSION}",
                    params.protocol_version
                )),
            ));
        }
        let snapshot = handle.snapshot();
        *initialized = true;
        let result = InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            server_version: snapshot.version,
            instance_id: snapshot.instance_id,
            methods: METHODS.iter().map(|method| method.to_string()).collect(),
        };
        return Ok(DispatchOutcome::value(serialize_result(result)?));
    }

    if !*initialized {
        return Err(RequestError::Application(
            DaemonControlError::ProtocolError(format!(
                "method '{}' called before initialize",
                request.method
            )),
        ));
    }

    let control_policy = handle.control_policy();
    if let Err(error) = authorize_method(
        &request.method,
        peer_uid,
        daemon_uid,
        Some(actor),
        control_policy.as_deref(),
    ) {
        return Err(RequestError::Application(error));
    }

    match request.method.as_str() {
        "ping" => {
            ensure_no_params(request.params.clone())?;
            Ok(DispatchOutcome::value(json!({})))
        }
        "auth.resolve" => {
            ensure_no_params(request.params.clone())?;
            Ok(DispatchOutcome::value(serialize_result(actor)?))
        }
        "agent.add" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct AgentAddParams {
                name: String,
                #[serde(default)]
                owner_user: Option<String>,
            }
            let params: AgentAddParams = parse_params(request.params.clone())?;
            let issued = handle
                .agent_add(&params.name, params.owner_user.as_deref())
                .await
                .map_err(RequestError::Application)?;
            record_admin_audit(
                handle,
                actor,
                nod_domain::audit::AuditOperation::agent(),
                format!(
                    "agent add {} id={}",
                    issued.credential.agent, issued.credential.id
                ),
            )
            .await?;
            Ok(DispatchOutcome::value(serialize_result(issued)?))
        }
        "agent.list" => {
            ensure_no_params(request.params.clone())?;
            let agents = handle
                .agent_list()
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(
                json!({ "agents": agents }),
            )?))
        }
        "agent.revoke" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct AgentRevokeParams {
                #[serde(default)]
                name: Option<String>,
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                identifier: Option<String>,
            }
            let params: AgentRevokeParams = parse_params(request.params.clone())?;
            let identifier = params
                .identifier
                .or(params.id)
                .or(params.name)
                .ok_or_else(|| RequestError::InvalidParams("name or id is required".into()))?;
            let revoked = handle
                .agent_revoke(&identifier)
                .await
                .map_err(RequestError::Application)?;
            record_admin_audit(
                handle,
                actor,
                nod_domain::audit::AuditOperation::agent(),
                format!("agent revoke {} id={}", revoked.agent, revoked.id),
            )
            .await?;
            Ok(DispatchOutcome::value(serialize_result(revoked)?))
        }
        "agent.rotate" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct AgentRotateParams {
                name: String,
            }
            let params: AgentRotateParams = parse_params(request.params.clone())?;
            let issued = handle
                .agent_rotate(&params.name)
                .await
                .map_err(RequestError::Application)?;
            record_admin_audit(
                handle,
                actor,
                nod_domain::audit::AuditOperation::agent(),
                format!(
                    "agent rotate {} id={}",
                    issued.credential.agent, issued.credential.id
                ),
            )
            .await?;
            Ok(DispatchOutcome::value(serialize_result(issued)?))
        }
        "approval.create" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ApprovalCreateParams {
                #[serde(default)]
                capability: Option<String>,
                #[serde(default)]
                plan_hash: Option<String>,
                #[serde(default)]
                ttl_secs: Option<u64>,
                #[serde(default)]
                request_id: Option<uuid::Uuid>,
            }
            let params: ApprovalCreateParams = parse_params(request.params.clone())?;
            let approval = handle
                .approval_create(
                    actor,
                    params.capability.as_deref(),
                    params.plan_hash.as_deref(),
                    params.ttl_secs,
                    params.request_id,
                )
                .await
                .map_err(RequestError::Application)?;
            record_admin_audit(
                handle,
                actor,
                nod_domain::audit::AuditOperation::approval(),
                format!(
                    "approval create {} capability={}",
                    approval.id, approval.capability
                ),
            )
            .await?;
            Ok(DispatchOutcome::value(serialize_result(approval)?))
        }
        "approval.request" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ApprovalRequestParams {
                capability: String,
                #[serde(default)]
                plan_hash: Option<String>,
                reason: String,
                #[serde(default)]
                ttl_secs: Option<u64>,
            }
            let params: ApprovalRequestParams = parse_params(request.params.clone())?;
            let approval_request = handle
                .approval_request(
                    actor,
                    &params.capability,
                    params.plan_hash.as_deref(),
                    &params.reason,
                    params.ttl_secs,
                )
                .await
                .map_err(RequestError::Application)?;
            record_admin_audit(
                handle,
                actor,
                nod_domain::audit::AuditOperation::approval(),
                format!(
                    "approval request {} capability={}",
                    approval_request.id, approval_request.capability
                ),
            )
            .await?;
            Ok(DispatchOutcome::value(serialize_result(approval_request)?))
        }
        "approval.list" => {
            ensure_no_params(request.params.clone())?;
            let snapshot = handle
                .approval_list()
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(snapshot)?))
        }
        "approval.consume" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ApprovalConsumeParams {
                approval_id: uuid::Uuid,
                capability: String,
                #[serde(default)]
                plan_hash: Option<String>,
            }
            let params: ApprovalConsumeParams = parse_params(request.params.clone())?;
            let approval = handle
                .approval_consume(
                    actor,
                    params.approval_id,
                    &params.capability,
                    params.plan_hash.as_deref(),
                )
                .await
                .map_err(RequestError::Application)?;
            record_admin_audit(
                handle,
                actor,
                nod_domain::audit::AuditOperation::approval(),
                format!(
                    "approval consume {} capability={}",
                    approval.id, approval.capability
                ),
            )
            .await?;
            Ok(DispatchOutcome::value(serialize_result(approval)?))
        }
        "audit.record" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct AuditRecordParams {
                operation: nod_domain::audit::AuditOperation,
                #[serde(default)]
                host: Option<String>,
                outcome: String,
                #[serde(default)]
                revision: Option<String>,
                #[serde(default)]
                duration_ms: Option<u64>,
                #[serde(default)]
                detail: Option<String>,
                #[serde(default)]
                run_id: Option<String>,
                #[serde(default)]
                actor: Option<Actor>,
            }
            let params: AuditRecordParams = parse_params(request.params.clone())?;
            if let Some(client_actor) = &params.actor {
                if client_actor != actor {
                    return Err(RequestError::Application(DaemonControlError::Unauthorized(
                        "audit actor does not match the authenticated peer".to_string(),
                    )));
                }
            }
            let mut entry = nod_domain::audit::AuditEntry::new(
                params.host.unwrap_or_else(|| "daemon".to_string()),
                params.operation,
                params.outcome,
            );
            if let Some(revision) = params.revision {
                entry = entry.with_revision(revision);
            }
            if let Some(duration_ms) = params.duration_ms {
                entry = entry.with_duration_ms(duration_ms);
            }
            if let Some(detail) = params.detail {
                entry = entry.with_detail(detail);
            }
            if let Some(run_id) = params.run_id {
                entry = entry.with_run_id(Some(nod_domain::event::RunId(run_id)));
            }
            let signed = handle
                .audit_record(actor, entry)
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(signed)?))
        }
        "audit.list" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct AuditListParams {
                #[serde(default)]
                host: Option<String>,
                #[serde(default)]
                limit: Option<u32>,
            }
            let params: AuditListParams = parse_params(request.params.clone())?;
            let entries = handle
                .audit_list(params.host, params.limit.map(|value| value as usize))
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(
                json!({ "entries": entries }),
            )?))
        }
        "audit.verify" => {
            ensure_no_params(request.params.clone())?;
            let result = handle
                .audit_verify()
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(result)?))
        }
        "audit.info" => {
            ensure_no_params(request.params.clone())?;
            let info = handle
                .audit_info()
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(info)?))
        }
        "capability.execute" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct CapabilityExecuteParams {
                capability: String,
                #[serde(default)]
                arguments: Value,
                #[serde(default)]
                operation_id: Option<String>,
                #[serde(default)]
                idempotency_key: Option<String>,
                #[serde(default)]
                target: Option<String>,
                #[serde(default)]
                capability_version: Option<String>,
            }
            let params: CapabilityExecuteParams = parse_params(request.params.clone())?;
            let capability = NodeCapabilityId::parse(&params.capability)
                .map_err(|error| RequestError::Application(ApiError::from(error).into()))?;
            let operation_id = params
                .operation_id
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let idempotency_key = params
                .idempotency_key
                .unwrap_or_else(|| operation_id.clone());
            let principal = match &actor.agent {
                Some(agent) => Principal::local_agent(agent, Some(actor.user.clone())),
                None => {
                    Principal::local_user(actor.user.clone(), Some(actor.uid), actor.groups.clone())
                }
            };
            let capability_request = CapabilityRequest {
                operation_id,
                idempotency_key,
                capability,
                capability_version: params.capability_version,
                target: params.target.unwrap_or_else(|| "local".to_string()),
                arguments: if params.arguments.is_null() {
                    serde_json::json!({})
                } else {
                    params.arguments
                },
                actor_chain: vec![principal],
                plan_hash: None,
                delegation_grant: None,
                approval_assertion: None,
                authority_epoch: None,
                deadline: None,
                peer: None,
            };
            let result = handle
                .execute_capability(capability_request, None)
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(
                serde_json::json!({
                    "result": result.result,
                    "duration_ms": result.duration_ms,
                }),
            )?))
        }
        "status" => {
            ensure_no_params(request.params.clone())?;
            Ok(DispatchOutcome::value(serialize_result(handle.snapshot())?))
        }
        "events.read" => {
            let params: EventsReadParams = parse_params(request.params.clone())?;
            let page = handle
                .events_read(params.after, params.tail, params.limit)
                .await
                .map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(serialize_result(page)?))
        }
        "events.follow" => {
            let params: EventsFollowParams = parse_params(request.params.clone())?;
            let subscription = handle
                .events_follow(params.after)
                .await
                .map_err(RequestError::Application)?;
            let result = json!({ "subscription_id": subscription.subscription_id });
            Ok(DispatchOutcome {
                result,
                follow: Some(subscription),
                flush_before_reply: false,
            })
        }
        "events.unsubscribe" => {
            let params: EventsUnsubscribeParams = parse_params(request.params.clone())?;
            if let Some(mut entry) = subscriptions.remove(&params.subscription_id) {
                if let Some(stop) = entry.stop.take() {
                    let _ = stop.send(StopReason::Unsubscribe);
                }
                let _ = entry.join.await;
            }
            Ok(DispatchOutcome::value(json!({})))
        }
        "trigger" => {
            ensure_no_params(request.params.clone())?;
            let outcome = handle.trigger().await.map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(json!({ "outcome": outcome })))
        }
        "pause" => {
            ensure_no_params(request.params.clone())?;
            handle.pause().await.map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(json!({ "paused": true })))
        }
        "resume" => {
            ensure_no_params(request.params.clone())?;
            handle.resume().await.map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(json!({ "paused": false })))
        }
        "reload" => {
            ensure_no_params(request.params.clone())?;
            let integrations = handle.reload().await.map_err(RequestError::Application)?;
            Ok(DispatchOutcome::value(
                json!({ "integrations": integrations }),
            ))
        }
        "drain" => {
            ensure_no_params(request.params.clone())?;
            handle.drain().await.map_err(RequestError::Application)?;
            Ok(DispatchOutcome {
                result: json!({ "draining": true }),
                follow: None,
                flush_before_reply: true,
            })
        }
        other => Err(RequestError::MethodNotFound(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tokio::sync::mpsc;

    fn subscription_with(items: Vec<FollowItem>) -> EventSubscription {
        let (tx, rx) = mpsc::channel(8);
        for item in items {
            tx.try_send(item).unwrap();
        }
        drop(tx);
        EventSubscription {
            subscription_id: "sub-1".to_string(),
            receiver: rx,
        }
    }

    fn decode(outgoing: Outgoing) -> Value {
        serde_json::from_str(&outgoing.line).unwrap()
    }

    #[tokio::test]
    async fn subscription_closed_lagged_emits_events_closed() {
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel();
        let mut subscriptions = HashMap::new();
        spawn_subscription(
            subscription_with(vec![FollowItem::Closed(FollowCloseReason::Lagged)]),
            writer_tx,
            &mut subscriptions,
        );
        let outgoing = writer_rx.recv().await.unwrap();
        let value = decode(outgoing);
        assert_eq!(value["method"], "events.closed");
        assert_eq!(value["params"]["subscription_id"], "sub-1");
        assert_eq!(value["params"]["reason"], "lagged");
        let entry = subscriptions.remove("sub-1").unwrap();
        let _ = entry.join.await;
    }

    #[tokio::test]
    async fn unsubscribe_stops_without_a_closed_notification() {
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel();
        let mut subscriptions = HashMap::new();
        spawn_subscription(subscription_with(Vec::new()), writer_tx, &mut subscriptions);
        let mut entry = subscriptions.remove("sub-1").unwrap();
        entry
            .stop
            .take()
            .unwrap()
            .send(StopReason::Unsubscribe)
            .unwrap();
        let _ = entry.join.await;
        assert!(writer_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn shutdown_stop_emits_closed_shutdown() {
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel();
        let mut subscriptions = HashMap::new();
        spawn_subscription(subscription_with(Vec::new()), writer_tx, &mut subscriptions);
        let mut entry = subscriptions.remove("sub-1").unwrap();
        entry
            .stop
            .take()
            .unwrap()
            .send(StopReason::Shutdown)
            .unwrap();
        let _ = entry.join.await;
        let value = decode(writer_rx.recv().await.unwrap());
        assert_eq!(value["method"], "events.closed");
        assert_eq!(value["params"]["reason"], "shutdown");
    }
}
