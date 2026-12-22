//! JSON-RPC client and concrete [`DaemonControlPort`] implementation.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader, ReadHalf, WriteHalf};
use tokio::net::UnixStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use crate::domain::actor::Actor;
use crate::domain::agent::{AgentCredentialMetadata, IssuedAgentCredential};
use crate::domain::control::{
    EventSubscription, FollowCloseReason, FollowItem, ResolvedDaemonTarget, RuntimeSnapshot,
    TriggerOutcome, DEFAULT_DAEMON_SOCKET,
};
use crate::domain::event::{EventCursor, EventsPage};
use crate::domain::host::SshProfile;
use crate::domain::ports::approval_store::{Approval, ApprovalRequest, ApprovalSnapshot};
use crate::domain::ports::audit_store::{AuditInfo, AuditVerifyResult};
use crate::domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};
use crate::domain::ssh_args::build_ssh_bridge_args;
use crate::infrastructure::control::protocol::{
    daemon_error_from_rpc, encode_request_with_auth, read_frame, write_frame,
    EventsClosedNotification, EventsEventNotification, IncomingMessage, InitializeParams,
    InitializeResult, RequestAuth, RequestId, MAX_FRAME_BYTES, PROTOCOL_VERSION,
};
use crate::infrastructure::deployment::ssh_cli_deployer::looks_like_auth_failure;

/// Client name sent in the handshake.
const CLIENT_NAME: &str = "nod";
/// Client version sent in the handshake.
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Capacity of the client-side follow delivery channel.
const FOLLOW_CHANNEL_CAPACITY: usize = 256;

/// Local daemon socket path, honouring `NOD_DAEMON_SOCKET` for tests and
/// isolated deployments when set.
pub fn local_daemon_socket() -> String {
    std::env::var("NOD_DAEMON_SOCKET")
        .ok()
        .filter(|socket| !socket.is_empty())
        .unwrap_or_else(|| DEFAULT_DAEMON_SOCKET.to_string())
}

/// Reads `NOD_AGENT_TOKEN` when set and non-empty.
pub fn agent_token_from_env() -> Option<String> {
    std::env::var("NOD_AGENT_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
}

/// Generic newline-delimited JSON-RPC 2.0 client over any async reader/writer.
pub struct JsonRpcClient<R, W> {
    reader: BufReader<R>,
    writer: W,
    next_id: i64,
    agent_token: Option<String>,
}

impl<R, W> JsonRpcClient<R, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Builds a client over a reader and writer pair.
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            agent_token: None,
        }
    }

    /// Attaches an agent token sent as the request auth extension.
    pub fn with_agent_token(mut self, token: Option<String>) -> Self {
        self.agent_token = token;
        self
    }

    /// Sends one request and returns its result value.
    pub async fn request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, DaemonControlError> {
        let id = RequestId::Number(self.next_id);
        self.next_id += 1;
        let auth = self.agent_token.as_ref().map(|token| RequestAuth {
            agent_token: Some(token.clone()),
        });
        let line =
            encode_request_with_auth(&id, method, &params, auth.as_ref()).map_err(|error| {
                DaemonControlError::Internal(format!("cannot encode request: {error}"))
            })?;
        write_frame(&mut self.writer, &line)
            .await
            .map_err(|error| {
                DaemonControlError::Unavailable(format!("cannot write to daemon: {error}"))
            })?;

        loop {
            let Some(message) = self.read_message().await? else {
                return Err(DaemonControlError::Unavailable(
                    "daemon closed the control connection".to_string(),
                ));
            };
            match message {
                IncomingMessage::Success(response) => {
                    if response.id == id {
                        return Ok(response.result);
                    }
                    return Err(DaemonControlError::ProtocolError(format!(
                        "response id mismatch: expected {id:?}, got {:?}",
                        response.id
                    )));
                }
                IncomingMessage::Error(response) => {
                    if response.id == id || response.id.is_null() {
                        return Err(daemon_error_from_rpc(response.error));
                    }
                    return Err(DaemonControlError::ProtocolError(format!(
                        "error response id mismatch: expected {id:?}, got {:?}",
                        response.id
                    )));
                }
                IncomingMessage::Notification(_) => continue,
                IncomingMessage::Request(_) => {
                    return Err(DaemonControlError::ProtocolError(
                        "server sent a request to a client".to_string(),
                    ))
                }
            }
        }
    }

    /// Performs the initialize handshake with protocol version 1.
    pub async fn initialize(
        &mut self,
        client_name: &str,
        client_version: &str,
    ) -> Result<InitializeResult, DaemonControlError> {
        let params = serde_json::to_value(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client: crate::infrastructure::control::protocol::ClientInfo {
                name: client_name.to_string(),
                version: client_version.to_string(),
            },
        })
        .map_err(|error| {
            DaemonControlError::Internal(format!("cannot encode initialize: {error}"))
        })?;
        let value = self.request("initialize", params).await?;
        let result: InitializeResult = serde_json::from_value(value).map_err(|error| {
            DaemonControlError::ProtocolError(format!("invalid initialize result: {error}"))
        })?;
        if result.protocol_version != PROTOCOL_VERSION {
            return Err(DaemonControlError::VersionMismatch(format!(
                "server negotiated protocol version {}; expected {PROTOCOL_VERSION}",
                result.protocol_version
            )));
        }
        Ok(result)
    }

    /// Sends `events.unsubscribe` for one subscription id.
    pub async fn unsubscribe(&mut self, subscription_id: &str) -> Result<(), DaemonControlError> {
        let _ = self
            .request(
                "events.unsubscribe",
                json!({ "subscription_id": subscription_id }),
            )
            .await?;
        Ok(())
    }

    /// Sends `ping`.
    pub async fn ping(&mut self) -> Result<(), DaemonControlError> {
        let _ = self.request("ping", json!({})).await?;
        Ok(())
    }

    /// Reads the next message, or `None` on clean EOF.
    pub async fn read_message(&mut self) -> Result<Option<IncomingMessage>, DaemonControlError> {
        match read_frame(&mut self.reader, MAX_FRAME_BYTES)
            .await
            .map_err(|error| {
                DaemonControlError::Unavailable(format!("cannot read from daemon: {error}"))
            })? {
            crate::infrastructure::control::protocol::Frame::Eof => Ok(None),
            crate::infrastructure::control::protocol::Frame::Oversized => {
                Err(DaemonControlError::ProtocolError(format!(
                    "response frame exceeds maximum size of {MAX_FRAME_BYTES} bytes"
                )))
            }
            crate::infrastructure::control::protocol::Frame::Line(bytes) => {
                let line = String::from_utf8(bytes).map_err(|error| {
                    DaemonControlError::ProtocolError(format!("response is not UTF-8: {error}"))
                })?;
                crate::infrastructure::control::protocol::parse_message_line(&line)
                    .map(Some)
                    .map_err(|failure| {
                        DaemonControlError::ProtocolError(format!(
                            "invalid JSON-RPC response: {failure:?}"
                        ))
                    })
            }
        }
    }
}

type LocalClient = JsonRpcClient<ReadHalf<UnixStream>, WriteHalf<UnixStream>>;

struct SshSession {
    client: JsonRpcClient<ChildStdout, ChildStdin>,
    child: Child,
    stderr: tokio::task::JoinHandle<String>,
}

impl SshSession {
    async fn finish(self) {
        let SshSession {
            client: _,
            mut child,
            stderr,
        } = self;
        let _ = child.start_kill();
        let _ = child.wait().await;
        let _ = stderr.await;
    }

    async fn classify(self, error: DaemonControlError) -> DaemonControlError {
        let SshSession {
            client: _,
            mut child,
            stderr,
        } = self;
        let transport_failure = matches!(error, DaemonControlError::Unavailable(_));
        let _ = child.start_kill();
        let _ = child.wait().await;
        let stderr_text = match tokio::time::timeout(Duration::from_secs(2), stderr).await {
            Ok(Ok(text)) => text,
            Ok(Err(_)) | Err(_) => String::new(),
        };
        if !transport_failure {
            return error;
        }
        if looks_like_auth_failure(&stderr_text) {
            return DaemonControlError::Unauthorized(format!(
                "ssh authentication failed: {}",
                stderr_text.trim()
            ));
        }
        if !stderr_text.trim().is_empty() {
            return DaemonControlError::Unavailable(format!("{error}: {}", stderr_text.trim()));
        }
        error
    }
}

async fn connect_local(
    socket: &str,
    agent_token: Option<&str>,
) -> Result<LocalClient, DaemonControlError> {
    let stream = UnixStream::connect(socket).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            DaemonControlError::Unauthorized(format!(
                "permission denied connecting to daemon socket {socket}"
            ))
        } else {
            DaemonControlError::Unavailable(format!(
                "cannot connect to daemon socket {socket}: {error}"
            ))
        }
    })?;
    let (read_half, write_half) = tokio::io::split(stream);
    let mut client =
        JsonRpcClient::new(read_half, write_half).with_agent_token(agent_token.map(str::to_string));
    client.initialize(CLIENT_NAME, CLIENT_VERSION).await?;
    Ok(client)
}

async fn spawn_ssh(
    host: &str,
    profile: &SshProfile,
    socket: &str,
) -> Result<SshSession, DaemonControlError> {
    let args = build_ssh_bridge_args(profile, host, socket);
    let mut command = Command::new("ssh");
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        DaemonControlError::Unavailable(format!("cannot launch ssh for {host}: {error}"))
    })?;
    let stdin = child.stdin.take().ok_or_else(|| {
        DaemonControlError::Unavailable(format!("ssh for {host} has no stdin pipe"))
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        DaemonControlError::Unavailable(format!("ssh for {host} has no stdout pipe"))
    })?;
    let mut stderr_pipe = child.stderr.take().ok_or_else(|| {
        DaemonControlError::Unavailable(format!("ssh for {host} has no stderr pipe"))
    })?;
    let stderr = tokio::spawn(async move {
        let mut text = String::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stderr_pipe.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => text.push_str(&String::from_utf8_lossy(&buffer[..read])),
                Err(_) => break,
            }
        }
        text
    });
    Ok(SshSession {
        client: JsonRpcClient::new(stdout, stdin),
        child,
        stderr,
    })
}

async fn connect_ssh(
    host: &str,
    profile: &SshProfile,
    socket: &str,
    agent_token: Option<&str>,
) -> Result<SshSession, DaemonControlError> {
    let mut session = spawn_ssh(host, profile, socket).await?;
    session.client = session
        .client
        .with_agent_token(agent_token.map(str::to_string));
    match session.client.initialize(CLIENT_NAME, CLIENT_VERSION).await {
        Ok(_) => Ok(session),
        Err(error) => Err(session.classify(error).await),
    }
}

fn parse_result<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, DaemonControlError> {
    serde_json::from_value(value).map_err(|error| {
        DaemonControlError::ProtocolError(format!("invalid {what} result: {error}"))
    })
}

#[derive(Debug, Deserialize)]
struct TriggerResult {
    outcome: TriggerOutcome,
}

#[derive(Debug, Deserialize)]
struct ReloadResult {
    providers: u32,
}

#[derive(Debug, Deserialize)]
struct FollowResult {
    subscription_id: String,
}

#[derive(Debug, Deserialize)]
struct BoolResult {
    #[allow(dead_code)]
    paused: Option<bool>,
    #[allow(dead_code)]
    draining: Option<bool>,
}

fn closed_reason(reason: &str) -> FollowCloseReason {
    match reason {
        "lagged" => FollowCloseReason::Lagged,
        _ => FollowCloseReason::Shutdown,
    }
}

/// Concrete daemon control client implementing local UDS and SSH-bridge
/// transports.
#[derive(Clone, Default)]
pub struct DaemonClient {
    agent_token: Option<String>,
}

impl std::fmt::Debug for DaemonClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonClient")
            .field("has_agent_token", &self.agent_token.is_some())
            .finish()
    }
}

impl DaemonClient {
    /// Builds a client with default local and SSH transports.
    pub fn new() -> Self {
        Self { agent_token: None }
    }

    /// Builds a client that sends `NOD_AGENT_TOKEN` when configured.
    pub fn from_env() -> Self {
        Self {
            agent_token: agent_token_from_env(),
        }
    }

    /// Attaches an explicit agent token.
    pub fn with_agent_token(mut self, token: Option<String>) -> Self {
        self.agent_token = token.filter(|value| !value.is_empty());
        self
    }

    async fn request(
        &self,
        target: &ResolvedDaemonTarget,
        method: &str,
        params: Value,
    ) -> Result<Value, DaemonControlError> {
        match target {
            ResolvedDaemonTarget::Local { socket } => {
                let mut client = connect_local(socket, self.agent_token.as_deref()).await?;
                client.request(method, params).await
            }
            ResolvedDaemonTarget::Ssh {
                host,
                profile,
                socket,
            } => {
                let mut session =
                    connect_ssh(host, profile, socket, self.agent_token.as_deref()).await?;
                match session.client.request(method, params).await {
                    Ok(value) => {
                        session.finish().await;
                        Ok(value)
                    }
                    Err(error) => Err(session.classify(error).await),
                }
            }
        }
    }

    /// Resolves the peer actor for this client's token.
    pub async fn auth_resolve(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<Actor, DaemonControlError> {
        let value = self.request(target, "auth.resolve", json!({})).await?;
        parse_result(value, "auth.resolve")
    }

    /// Adds an agent credential (admin control method).
    pub async fn agent_add(
        &self,
        target: &ResolvedDaemonTarget,
        name: &str,
        owner_user: Option<&str>,
    ) -> Result<IssuedAgentCredential, DaemonControlError> {
        let value = self
            .request(
                target,
                "agent.add",
                json!({ "name": name, "owner_user": owner_user }),
            )
            .await?;
        parse_result(value, "agent.add")
    }

    /// Lists agent credentials (admin control method).
    pub async fn agent_list(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<Vec<AgentCredentialMetadata>, DaemonControlError> {
        #[derive(Debug, Deserialize)]
        struct AgentListResult {
            agents: Vec<AgentCredentialMetadata>,
        }
        let value = self.request(target, "agent.list", json!({})).await?;
        let result: AgentListResult = parse_result(value, "agent.list")?;
        Ok(result.agents)
    }

    /// Revokes an agent credential (admin control method).
    pub async fn agent_revoke(
        &self,
        target: &ResolvedDaemonTarget,
        identifier: &str,
    ) -> Result<AgentCredentialMetadata, DaemonControlError> {
        let value = self
            .request(target, "agent.revoke", json!({ "name": identifier }))
            .await?;
        parse_result(value, "agent.revoke")
    }

    /// Rotates an agent credential (admin control method).
    pub async fn agent_rotate(
        &self,
        target: &ResolvedDaemonTarget,
        name: &str,
    ) -> Result<IssuedAgentCredential, DaemonControlError> {
        let value = self
            .request(target, "agent.rotate", json!({ "name": name }))
            .await?;
        parse_result(value, "agent.rotate")
    }

    /// Creates an approval or approves a pending request by id.
    #[allow(clippy::too_many_arguments)]
    pub async fn approval_create(
        &self,
        target: &ResolvedDaemonTarget,
        capability: Option<&str>,
        plan_hash: Option<&str>,
        ttl_secs: Option<u64>,
        request_id: Option<uuid::Uuid>,
    ) -> Result<Approval, DaemonControlError> {
        let value = self
            .request(
                target,
                "approval.create",
                json!({
                    "capability": capability,
                    "plan_hash": plan_hash,
                    "ttl_secs": ttl_secs,
                    "request_id": request_id,
                }),
            )
            .await?;
        parse_result(value, "approval.create")
    }

    /// Creates a pending approval request.
    pub async fn approval_request(
        &self,
        target: &ResolvedDaemonTarget,
        capability: &str,
        plan_hash: Option<&str>,
        reason: &str,
        ttl_secs: Option<u64>,
    ) -> Result<ApprovalRequest, DaemonControlError> {
        let value = self
            .request(
                target,
                "approval.request",
                json!({
                    "capability": capability,
                    "plan_hash": plan_hash,
                    "reason": reason,
                    "ttl_secs": ttl_secs,
                }),
            )
            .await?;
        parse_result(value, "approval.request")
    }

    /// Lists approvals and pending requests.
    pub async fn approval_list(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<ApprovalSnapshot, DaemonControlError> {
        let value = self.request(target, "approval.list", json!({})).await?;
        parse_result(value, "approval.list")
    }

    /// Consumes an approval for the authenticated requester.
    pub async fn approval_consume(
        &self,
        target: &ResolvedDaemonTarget,
        approval_id: uuid::Uuid,
        capability: &str,
        plan_hash: Option<&str>,
    ) -> Result<Approval, DaemonControlError> {
        let value = self
            .request(
                target,
                "approval.consume",
                json!({
                    "approval_id": approval_id,
                    "capability": capability,
                    "plan_hash": plan_hash,
                }),
            )
            .await?;
        parse_result(value, "approval.consume")
    }

    /// Appends a signed audit entry; the daemon assigns actor and timestamp.
    pub async fn audit_record(
        &self,
        target: &ResolvedDaemonTarget,
        entry: &crate::domain::audit::AuditEntry,
    ) -> Result<crate::domain::audit::AuditEntry, DaemonControlError> {
        let value = self
            .request(
                target,
                "audit.record",
                json!({
                    "operation": entry.operation,
                    "host": entry.host,
                    "outcome": entry.outcome,
                    "revision": entry.revision,
                    "duration_ms": entry.duration_ms,
                    "detail": entry.detail,
                    "run_id": entry.run_id.as_ref().map(|run| run.as_str()),
                    "actor": entry.actor,
                }),
            )
            .await?;
        parse_result(value, "audit.record")
    }

    /// Lists signed audit entries newest-first.
    pub async fn audit_list(
        &self,
        target: &ResolvedDaemonTarget,
        host: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<crate::domain::audit::AuditEntry>, DaemonControlError> {
        #[derive(Debug, Deserialize)]
        struct AuditListResult {
            entries: Vec<crate::domain::audit::AuditEntry>,
        }
        let value = self
            .request(
                target,
                "audit.list",
                json!({
                    "host": host,
                    "limit": limit.map(|value| u32::try_from(value).unwrap_or(u32::MAX)),
                }),
            )
            .await?;
        let result: AuditListResult = parse_result(value, "audit.list")?;
        Ok(result.entries)
    }

    /// Verifies the signed audit log.
    pub async fn audit_verify(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<AuditVerifyResult, DaemonControlError> {
        let value = self.request(target, "audit.verify", json!({})).await?;
        parse_result(value, "audit.verify")
    }

    /// Returns the daemon audit public key information.
    pub async fn audit_info(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<AuditInfo, DaemonControlError> {
        let value = self.request(target, "audit.info", json!({})).await?;
        parse_result(value, "audit.info")
    }

    /// Sends `ping` to the target.
    pub async fn ping(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
        let _ = self.request(target, "ping", json!({})).await?;
        Ok(())
    }

    async fn follow(
        &self,
        target: &ResolvedDaemonTarget,
        after: Option<EventCursor>,
    ) -> Result<EventSubscription, DaemonControlError> {
        let params = json!({ "after": after });
        match target {
            ResolvedDaemonTarget::Local { socket } => {
                let mut client = connect_local(socket, self.agent_token.as_deref()).await?;
                let value = client.request("events.follow", params).await?;
                let result: FollowResult = parse_result(value, "events.follow")?;
                let subscription_id = result.subscription_id;
                let (tx, rx) = mpsc::channel(FOLLOW_CHANNEL_CAPACITY);
                let task_id = subscription_id.clone();
                tokio::spawn(async move {
                    loop {
                        match client.read_message().await {
                            Ok(Some(IncomingMessage::Notification(notification))) => {
                                match notification.method.as_str() {
                                    "events.event" => {
                                        if let Ok(params) =
                                            serde_json::from_value::<EventsEventNotification>(
                                                notification.params,
                                            )
                                        {
                                            if params.subscription_id == task_id
                                                && tx
                                                    .send(FollowItem::Event(params.record))
                                                    .await
                                                    .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                    "events.closed" => {
                                        if let Ok(params) =
                                            serde_json::from_value::<EventsClosedNotification>(
                                                notification.params,
                                            )
                                        {
                                            if params.subscription_id == task_id {
                                                let _ = tx
                                                    .send(FollowItem::Closed(closed_reason(
                                                        &params.reason,
                                                    )))
                                                    .await;
                                                break;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => {
                                let _ = tx
                                    .send(FollowItem::Closed(FollowCloseReason::Shutdown))
                                    .await;
                                break;
                            }
                        }
                    }
                });
                Ok(EventSubscription {
                    subscription_id,
                    receiver: rx,
                })
            }
            ResolvedDaemonTarget::Ssh {
                host,
                profile,
                socket,
            } => {
                let mut session =
                    connect_ssh(host, profile, socket, self.agent_token.as_deref()).await?;
                let value = match session.client.request("events.follow", params).await {
                    Ok(value) => value,
                    Err(error) => return Err(session.classify(error).await),
                };
                let result: FollowResult = parse_result(value, "events.follow")?;
                let subscription_id = result.subscription_id;
                let (tx, rx) = mpsc::channel(FOLLOW_CHANNEL_CAPACITY);
                let task_id = subscription_id.clone();
                tokio::spawn(async move {
                    loop {
                        match session.client.read_message().await {
                            Ok(Some(IncomingMessage::Notification(notification))) => {
                                match notification.method.as_str() {
                                    "events.event" => {
                                        if let Ok(params) =
                                            serde_json::from_value::<EventsEventNotification>(
                                                notification.params,
                                            )
                                        {
                                            if params.subscription_id == task_id
                                                && tx
                                                    .send(FollowItem::Event(params.record))
                                                    .await
                                                    .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                    "events.closed" => {
                                        if let Ok(params) =
                                            serde_json::from_value::<EventsClosedNotification>(
                                                notification.params,
                                            )
                                        {
                                            if params.subscription_id == task_id {
                                                let _ = tx
                                                    .send(FollowItem::Closed(closed_reason(
                                                        &params.reason,
                                                    )))
                                                    .await;
                                                break;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => {
                                let _ = tx
                                    .send(FollowItem::Closed(FollowCloseReason::Shutdown))
                                    .await;
                                break;
                            }
                        }
                    }
                    session.finish().await;
                });
                Ok(EventSubscription {
                    subscription_id,
                    receiver: rx,
                })
            }
        }
    }
}

#[async_trait]
impl DaemonControlPort for DaemonClient {
    async fn auth_resolve(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<Actor, DaemonControlError> {
        DaemonClient::auth_resolve(self, target).await
    }

    async fn status(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<RuntimeSnapshot, DaemonControlError> {
        let value = self.request(target, "status", json!({})).await?;
        parse_result(value, "status")
    }

    async fn events_read(
        &self,
        target: &ResolvedDaemonTarget,
        after: Option<&EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, DaemonControlError> {
        let value = self
            .request(
                target,
                "events.read",
                json!({ "after": after, "tail": tail, "limit": limit }),
            )
            .await?;
        parse_result(value, "events.read")
    }

    async fn events_follow(
        &self,
        target: &ResolvedDaemonTarget,
        after: Option<EventCursor>,
    ) -> Result<EventSubscription, DaemonControlError> {
        self.follow(target, after).await
    }

    async fn trigger(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<TriggerOutcome, DaemonControlError> {
        let value = self.request(target, "trigger", json!({})).await?;
        let result: TriggerResult = parse_result(value, "trigger")?;
        Ok(result.outcome)
    }

    async fn pause(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
        let value = self.request(target, "pause", json!({})).await?;
        let _: BoolResult = parse_result(value, "pause")?;
        Ok(())
    }

    async fn resume(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
        let value = self.request(target, "resume", json!({})).await?;
        let _: BoolResult = parse_result(value, "resume")?;
        Ok(())
    }

    async fn reload(&self, target: &ResolvedDaemonTarget) -> Result<u32, DaemonControlError> {
        let value = self.request(target, "reload", json!({})).await?;
        let result: ReloadResult = parse_result(value, "reload")?;
        Ok(result.providers)
    }

    async fn drain(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
        let value = self.request(target, "drain", json!({})).await?;
        let _: BoolResult = parse_result(value, "drain")?;
        Ok(())
    }

    async fn approval_create(
        &self,
        target: &ResolvedDaemonTarget,
        capability: Option<&str>,
        plan_hash: Option<&str>,
        ttl_secs: Option<u64>,
        request_id: Option<uuid::Uuid>,
    ) -> Result<Approval, DaemonControlError> {
        DaemonClient::approval_create(self, target, capability, plan_hash, ttl_secs, request_id)
            .await
    }

    async fn approval_request(
        &self,
        target: &ResolvedDaemonTarget,
        capability: &str,
        plan_hash: Option<&str>,
        reason: &str,
        ttl_secs: Option<u64>,
    ) -> Result<ApprovalRequest, DaemonControlError> {
        DaemonClient::approval_request(self, target, capability, plan_hash, reason, ttl_secs).await
    }

    async fn approval_list(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<ApprovalSnapshot, DaemonControlError> {
        DaemonClient::approval_list(self, target).await
    }

    async fn approval_consume(
        &self,
        target: &ResolvedDaemonTarget,
        approval_id: uuid::Uuid,
        capability: &str,
        plan_hash: Option<&str>,
    ) -> Result<Approval, DaemonControlError> {
        DaemonClient::approval_consume(self, target, approval_id, capability, plan_hash).await
    }

    async fn audit_record(
        &self,
        target: &ResolvedDaemonTarget,
        entry: &crate::domain::audit::AuditEntry,
    ) -> Result<crate::domain::audit::AuditEntry, DaemonControlError> {
        DaemonClient::audit_record(self, target, entry).await
    }

    async fn audit_list(
        &self,
        target: &ResolvedDaemonTarget,
        host: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<crate::domain::audit::AuditEntry>, DaemonControlError> {
        DaemonClient::audit_list(self, target, host, limit).await
    }

    async fn audit_verify(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<AuditVerifyResult, DaemonControlError> {
        DaemonClient::audit_verify(self, target).await
    }

    async fn audit_info(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<AuditInfo, DaemonControlError> {
        DaemonClient::audit_info(self, target).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::event::{Event, EventRecord};
    use crate::domain::time::from_unix_secs;
    use crate::infrastructure::control::protocol::{
        closed_notification, event_notification, OutgoingMessage,
    };
    use tokio::io::duplex;

    async fn write_outgoing<W: AsyncWrite + Unpin>(writer: &mut W, message: OutgoingMessage) {
        let line = crate::infrastructure::control::protocol::encode_message(&message).unwrap();
        write_frame(writer, &line).await.unwrap();
    }

    #[tokio::test]
    async fn generic_client_initializes_and_handles_errors() {
        let (client_io, server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, mut server_write) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let frame = read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap();
            let crate::infrastructure::control::protocol::Frame::Line(bytes) = frame else {
                panic!("expected line");
            };
            let line = String::from_utf8(bytes).unwrap();
            let parsed =
                crate::infrastructure::control::protocol::parse_message_line(&line).unwrap();
            let crate::infrastructure::control::protocol::IncomingMessage::Request(request) =
                parsed
            else {
                panic!("expected request");
            };
            assert_eq!(request.method, "initialize");
            let result = json!({
                "protocol_version": 1,
                "server_version": "3.0.0",
                "instance_id": "i",
                "methods": ["status"]
            });
            write_outgoing(
                &mut server_write,
                OutgoingMessage::success(request.id, result),
            )
            .await;

            let frame = read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap();
            let crate::infrastructure::control::protocol::Frame::Line(bytes) = frame else {
                panic!("expected line");
            };
            let line = String::from_utf8(bytes).unwrap();
            let parsed =
                crate::infrastructure::control::protocol::parse_message_line(&line).unwrap();
            let crate::infrastructure::control::protocol::IncomingMessage::Request(request) =
                parsed
            else {
                panic!("expected request");
            };
            assert_eq!(request.method, "trigger");
            let error = crate::infrastructure::control::protocol::control_error_rpc_error(
                DaemonControlError::Paused,
            );
            write_outgoing(
                &mut server_write,
                OutgoingMessage::Error(crate::infrastructure::control::protocol::ErrorResponse {
                    jsonrpc: crate::infrastructure::control::protocol::JSONRPC_VERSION.to_string(),
                    id: request.id,
                    error,
                }),
            )
            .await;
        });

        let mut client = JsonRpcClient::new(client_read, client_write);
        let initialized = client.initialize("nod", "3.0.0").await.unwrap();
        assert_eq!(initialized.instance_id, "i");
        let error = client.request("trigger", json!({})).await.unwrap_err();
        assert_eq!(error, DaemonControlError::Paused);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn generic_client_follow_reads_notifications() {
        let (client_io, server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, mut server_write) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let frame = read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap();
            let crate::infrastructure::control::protocol::Frame::Line(bytes) = frame else {
                panic!("expected line");
            };
            let parsed = crate::infrastructure::control::protocol::parse_message_line(
                &String::from_utf8(bytes).unwrap(),
            )
            .unwrap();
            let crate::infrastructure::control::protocol::IncomingMessage::Request(request) =
                parsed
            else {
                panic!("expected request");
            };
            assert_eq!(request.method, "initialize");
            write_outgoing(
                &mut server_write,
                OutgoingMessage::success(
                    request.id,
                    json!({
                        "protocol_version": 1,
                        "server_version": "3.0.0",
                        "instance_id": "i",
                        "methods": ["events.follow"]
                    }),
                ),
            )
            .await;

            let frame = read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap();
            let crate::infrastructure::control::protocol::Frame::Line(bytes) = frame else {
                panic!("expected line");
            };
            let parsed = crate::infrastructure::control::protocol::parse_message_line(
                &String::from_utf8(bytes).unwrap(),
            )
            .unwrap();
            let crate::infrastructure::control::protocol::IncomingMessage::Request(request) =
                parsed
            else {
                panic!("expected request");
            };
            assert_eq!(request.method, "events.follow");
            write_outgoing(
                &mut server_write,
                OutgoingMessage::success(request.id, json!({ "subscription_id": "sub" })),
            )
            .await;
            let record = EventRecord {
                instance_id: "i".into(),
                seq: 1,
                at: from_unix_secs(1),
                event: Event::DaemonPaused {},
            };
            write_outgoing(&mut server_write, event_notification("sub", record)).await;
            write_outgoing(&mut server_write, closed_notification("sub", "shutdown")).await;
        });

        let mut client = JsonRpcClient::new(client_read, client_write);
        let initialized = client.initialize("nod", "3.0.0").await.unwrap();
        assert_eq!(initialized.instance_id, "i");
        let value = client
            .request("events.follow", json!({ "after": null }))
            .await
            .unwrap();
        assert_eq!(value["subscription_id"], "sub");
        let first = client.read_message().await.unwrap().unwrap();
        match first {
            IncomingMessage::Notification(notification) => {
                assert_eq!(notification.method, "events.event");
                assert_eq!(notification.params["subscription_id"], "sub");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let second = client.read_message().await.unwrap().unwrap();
        match second {
            IncomingMessage::Notification(notification) => {
                assert_eq!(notification.method, "events.closed");
                assert_eq!(notification.params["reason"], "shutdown");
            }
            other => panic!("unexpected: {other:?}"),
        }
        server.await.unwrap();
    }
}
