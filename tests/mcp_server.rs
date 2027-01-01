//! MCP stdio contract tests against the real `nod mcp` binary (ADR-049).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, JsonObject, NumberOrString, ProgressNotificationParam,
    ProgressToken, ProtocolVersion, ReadResourceRequestParams, RequestMetaObject, ResourceContents,
};
use rmcp::service::{
    ClientLifecycleMode, ClientServiceExt, NotificationContext, RoleClient, ServiceError,
};
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::ClientHandler;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use nod::domain::event::Event;
use nod::domain::ports::daemon_control::DaemonControlError;
use nod::infrastructure::control::protocol::{
    control_error_rpc_error, encode_message, parse_message_line, read_frame, write_frame,
    ErrorResponse, IncomingMessage, OutgoingMessage, RequestId, JSONRPC_VERSION, MAX_FRAME_BYTES,
};

fn snapshot_json() -> Value {
    json!({
        "schema_version": 1,
        "instance_id": "fake-instance",
        "pid": 4242,
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": "2023-11-14T22:13:20Z",
        "lifecycle": "running",
        "paused": false,
        "activity": { "kind": "idle" },
        "schedule": {
            "next_sweep_at": "2023-11-14T22:14:20Z",
            "next_gate_at": null,
            "interval_secs": 60,
            "gate_interval_secs": 0,
            "backoff_until": null,
            "backoff_rev": null
        },
        "integrations": [],
        "last_cycle": null,
        "pending_trigger": null,
        "last_gate": null,
        "metrics": {
            "cycles_started": 3,
            "cycles_finished": 2,
            "cycles_failed": 1,
            "hosts_deployed": 2,
            "hosts_rolled_back": 1,
            "hosts_failed": 1,
            "hosts_unreachable": 1,
            "integration_runs": 4,
            "integration_failures": 2,
            "gate_checks": 5,
            "gate_failures": 1,
            "events_emitted": 42,
            "last_cycle_duration_ms": 250,
            "uptime_secs": 99
        },
        "scope": { "targets": [], "all": false, "tag": null, "role": null },
        "repo": "origin/main",
        "branch": "main",
        "flake_path": "/flake",
        "state_dir": "/var/lib/nod"
    })
}

async fn spawn_fake_daemon(socket: PathBuf) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = handle_daemon_connection(stream).await;
            });
        }
    })
}

async fn send_message(
    writer: &mut tokio::io::WriteHalf<UnixStream>,
    message: OutgoingMessage,
) -> std::io::Result<()> {
    let line = encode_message(&message).unwrap();
    write_frame(writer, &line).await
}

async fn handle_daemon_connection(stream: UnixStream) -> std::io::Result<()> {
    let (read_half, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    loop {
        let frame = read_frame(&mut reader, MAX_FRAME_BYTES).await?;
        let nod::infrastructure::control::protocol::Frame::Line(bytes) = frame else {
            return Ok(());
        };
        let line = String::from_utf8(bytes).unwrap();
        let Ok(IncomingMessage::Request(request)) = parse_message_line(&line) else {
            continue;
        };
        let token = request
            .auth
            .as_ref()
            .and_then(|auth| auth.agent_token.as_deref());
        if let Some(token) = token {
            if token != "nod_valid" {
                let error = control_error_rpc_error(DaemonControlError::InvalidToken(
                    "invalid test token".into(),
                ));
                send_message(
                    &mut writer,
                    OutgoingMessage::Error(ErrorResponse {
                        jsonrpc: JSONRPC_VERSION.to_string(),
                        id: request.id,
                        error,
                    }),
                )
                .await?;
                continue;
            }
        }
        match request.method.as_str() {
            "initialize" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(
                        request.id,
                        json!({
                            "protocol_version": 1,
                            "server_version": env!("CARGO_PKG_VERSION"),
                            "instance_id": "fake-instance",
                            "methods": ["status", "trigger", "auth.resolve"]
                        }),
                    ),
                )
                .await?;
            }
            "auth.resolve" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(
                        request.id,
                        json!({
                            "uid": 1000,
                            "user": "philipp",
                            "groups": ["nod"],
                            "agent": token.map(|_| "ci")
                        }),
                    ),
                )
                .await?;
            }
            "status" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, snapshot_json()),
                )
                .await?;
            }
            "events.read" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(
                        request.id,
                        json!({
                            "records": [],
                            "next_cursor": null,
                            "latest_cursor": null,
                            "truncated": false
                        }),
                    ),
                )
                .await?;
            }
            "trigger" => {
                let error = control_error_rpc_error(DaemonControlError::Paused);
                send_message(
                    &mut writer,
                    OutgoingMessage::Error(ErrorResponse {
                        jsonrpc: JSONRPC_VERSION.to_string(),
                        id: request.id,
                        error,
                    }),
                )
                .await?;
            }
            "approval.request" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(
                        request.id,
                        json!({
                            "id": "11111111-1111-4111-8111-111111111111",
                            "capability": request.params.get("capability").and_then(Value::as_str).unwrap_or("deploy_apply"),
                            "plan_hash": request.params.get("plan_hash"),
                            "requester": { "uid": 1000, "user": "philipp", "groups": ["nod"] },
                            "reason": request.params.get("reason").and_then(Value::as_str).unwrap_or("reason"),
                            "created_at": "2023-11-14T22:13:20Z",
                            "expires_at": "2023-11-14T22:28:20Z",
                            "status": "pending"
                        }),
                    ),
                )
                .await?;
            }
            other => {
                send_message(
                    &mut writer,
                    OutgoingMessage::error(
                        request.id,
                        -32601,
                        format!("Method not found: {other}"),
                        None,
                    ),
                )
                .await?;
            }
        }
    }
}

fn args_map(entries: &[(&str, Value)]) -> JsonObject {
    let mut map = JsonObject::new();
    for (key, value) in entries {
        map.insert((*key).to_string(), value.clone());
    }
    map
}

async fn spawn_client(
    flake: &std::path::Path,
    read_only: bool,
) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    spawn_client_with_env(flake, read_only, &[]).await
}

async fn spawn_client_with_env(
    flake: &std::path::Path,
    read_only: bool,
    env: &[(&str, &str)],
) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"));
    command.args(["mcp", "--flake", flake.to_str().unwrap()]);
    if read_only {
        command.arg("--read-only");
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let (transport, _stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    ().serve(transport).await.expect("MCP client connects")
}

fn structured(result: &CallToolResult) -> &Value {
    result
        .structured_content
        .as_ref()
        .expect("structured content is present")
}

#[tokio::test]
async fn mcp_agent_token_resolves_per_tool_call_and_fails_closed() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let socket = dir.path().join("daemon.sock");
    let daemon = spawn_fake_daemon(socket.clone()).await;
    let socket_text = socket.to_str().unwrap();

    let client = spawn_client_with_env(
        &flake,
        false,
        &[
            ("NOD_DAEMON_SOCKET", socket_text),
            ("NOD_AGENT_TOKEN", "nod_valid"),
        ],
    )
    .await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_status")
                .with_arguments(args_map(&[("socket", json!(socket_text))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    assert_eq!(structured(&result)["ok"], true);

    let bad = spawn_client_with_env(
        &flake,
        false,
        &[
            ("NOD_DAEMON_SOCKET", socket_text),
            ("NOD_AGENT_TOKEN", "nod_invalid"),
        ],
    )
    .await;
    let result = bad
        .call_tool(
            CallToolRequestParams::new("daemon_status")
                .with_arguments(args_map(&[("socket", json!(socket_text))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let envelope = structured(&result);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["kind"], "auth");
    assert_eq!(envelope["error"]["code"], "auth.invalid_token");

    client.cancel().await.unwrap();
    bad.cancel().await.unwrap();
    daemon.abort();
}

#[tokio::test]
async fn mcp_approval_request_calls_daemon_and_returns_request_record() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let socket = dir.path().join("daemon.sock");
    let daemon = spawn_fake_daemon(socket.clone()).await;
    let socket_text = socket.to_str().unwrap();
    let client = spawn_client_with_env(&flake, false, &[("NOD_DAEMON_SOCKET", socket_text)]).await;

    let result = client
        .call_tool(
            CallToolRequestParams::new("approval_request").with_arguments(args_map(&[
                ("capability", json!("deploy_apply")),
                ("plan_hash", json!("sha256:abc")),
                ("reason", json!("need to deploy")),
                ("ttl_secs", json!(60)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    let envelope = structured(&result);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["operation"], "approval_request");
    assert_eq!(
        envelope["data"]["id"],
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(envelope["data"]["capability"], "deploy_apply");
    assert_eq!(envelope["data"]["plan_hash"], "sha256:abc");
    assert_eq!(envelope["data"]["status"], "pending");

    client.cancel().await.unwrap();
    daemon.abort();
}

#[tokio::test]
async fn mcp_lists_tools_and_calls_daemon_tools_over_socket() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let socket = dir.path().join("daemon.sock");
    let daemon = spawn_fake_daemon(socket.clone()).await;
    let client = spawn_client(&flake, false).await;

    let info = client.peer_info().expect("server info");
    let server_info = info.server_info.as_ref().expect("server identity");
    assert_eq!(server_info.name, "nod");
    assert_eq!(server_info.version, env!("CARGO_PKG_VERSION"));
    assert!(info
        .instructions
        .as_deref()
        .is_some_and(|text| text.contains("nod://guide")));
    assert!(info.capabilities.tools.is_some());
    assert!(info.capabilities.resources.is_some());

    let tools = client.list_tools(None).await.unwrap();
    assert_eq!(tools.tools.len(), 67);
    assert!(!tools
        .tools
        .iter()
        .any(|tool| tool.name == "capabilities_list"));
    assert_eq!(tools.tools[0].name, "fleet_status");
    let deploy = tools
        .tools
        .iter()
        .find(|tool| tool.name == "deploy_apply")
        .unwrap();
    let annotations = deploy.annotations.as_ref().unwrap();
    assert_eq!(annotations.read_only_hint, Some(false));
    assert_eq!(annotations.destructive_hint, Some(true));
    assert_eq!(annotations.idempotent_hint, Some(false));
    assert_eq!(annotations.open_world_hint, Some(true));
    assert!(deploy.input_schema.contains_key("$schema"));
    assert!(deploy.output_schema.is_some());
    let audit = tools
        .tools
        .iter()
        .find(|tool| tool.name == "audit_list")
        .unwrap();
    assert_eq!(
        audit.annotations.as_ref().unwrap().open_world_hint,
        Some(false)
    );
    let ownership = tools
        .tools
        .iter()
        .find(|tool| tool.name == "daemon_ownership")
        .unwrap();
    let ownership_annotations = ownership.annotations.as_ref().unwrap();
    assert_eq!(ownership_annotations.read_only_hint, Some(true));
    assert_eq!(ownership_annotations.open_world_hint, Some(true));
    let pull = tools
        .tools
        .iter()
        .find(|tool| tool.name == "store_pull")
        .unwrap();
    let pull_properties = pull
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap();
    assert!(pull_properties.contains_key("sources"));
    assert!(pull_properties.contains_key("root"));
    assert!(pull_properties.contains_key("closure_digest"));
    for removed in ["source", "transport", "manifest", "manifest_hash"] {
        assert!(
            !pull_properties.contains_key(removed),
            "stale field {removed}"
        );
    }
    let pull_required = pull
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .unwrap();
    assert!(pull_required.iter().any(|field| field == "sources"));
    assert!(pull_required.iter().any(|field| field == "root"));
    let pull_output = serde_json::to_string(pull.output_schema.as_ref().unwrap()).unwrap();
    assert!(pull_output.contains("StorePullReport"));
    assert!(pull_output.contains("paths_imported"));
    assert!(pull_output.contains("closure_digest"));
    assert!(!pull_output.contains("artifact_id"));
    let serve = tools
        .tools
        .iter()
        .find(|tool| tool.name == "store_serve")
        .unwrap();
    assert!(serve
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.contains_key("roots")
            && !properties.contains_key("paths")
            && !properties.contains_key("artifact_id")));
    let serve_output = serde_json::to_string(serve.output_schema.as_ref().unwrap()).unwrap();
    assert!(serve_output.contains("source_ticket"));
    assert!(serve_output.contains("ServedStoreClosure"));

    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_status")
                .with_arguments(args_map(&[("socket", json!(socket.to_str().unwrap()))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    let envelope = structured(&result);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["operation"], "daemon_status");
    assert_eq!(envelope["data"]["snapshot"]["pid"], 4242);
    let text = result.content[0].as_text().unwrap();
    let parsed: Value = serde_json::from_str(&text.text).unwrap();
    assert_eq!(&parsed, envelope);

    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_metrics")
                .with_arguments(args_map(&[("socket", json!(socket.to_str().unwrap()))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    let envelope = structured(&result);
    assert_eq!(envelope["operation"], "daemon_metrics");
    assert_eq!(envelope["data"]["metrics"]["cycles_started"], 3);
    assert_eq!(envelope["data"]["metrics"]["events_emitted"], 42);

    let missing_socket = dir.path().join("missing.sock");
    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_status").with_arguments(args_map(&[(
                "socket",
                json!(missing_socket.to_str().unwrap()),
            )])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let envelope = structured(&result);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["kind"], "unavailable");
    assert_eq!(envelope["error"]["code"], "daemon.unavailable");

    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_trigger")
                .with_arguments(args_map(&[("socket", json!(socket.to_str().unwrap()))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let envelope = structured(&result);
    assert_eq!(envelope["error"]["kind"], "refused");
    assert_eq!(envelope["error"]["code"], "daemon.paused");
    assert_eq!(envelope["error"]["retryable"], false);

    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_events").with_arguments(args_map(&[
                ("target", json!({ "socket": socket.to_str().unwrap() })),
                ("tail", json!(10)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    assert_eq!(structured(&result)["operation"], "daemon_events");
    assert_eq!(structured(&result)["data"]["records"], json!([]));

    let result = client
        .call_tool(
            CallToolRequestParams::new("fleet_status")
                .with_arguments(args_map(&[("bogus", json!(true))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(structured(&result)["error"]["kind"], "invalid_input");

    let result = client
        .call_tool(CallToolRequestParams::new("fleet_plan"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(structured(&result)["error"]["kind"], "invalid_input");

    let result = client
        .call_tool(
            CallToolRequestParams::new("fleet_plan")
                .with_arguments(args_map(&[("scope", json!({}))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(structured(&result)["error"]["code"], "scope.required");
    assert_eq!(structured(&result)["error"]["kind"], "invalid_input");

    let error = client
        .call_tool(CallToolRequestParams::new("not_a_tool"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ServiceError::McpError(ref data) if data.code == rmcp::model::ErrorCode::INVALID_PARAMS),
        "unexpected error: {error:?}"
    );

    let resources = client.list_resources(None).await.unwrap();
    assert_eq!(resources.resources.len(), 2);
    assert_eq!(resources.resources[0].uri, "nod://guide");
    assert_eq!(
        resources.resources[0].mime_type.as_deref(),
        Some("text/markdown")
    );
    assert_eq!(resources.resources[1].uri, "nod://capabilities");
    assert_eq!(
        resources.resources[1].mime_type.as_deref(),
        Some("application/json")
    );

    let guide = client
        .read_resource(ReadResourceRequestParams::new("nod://guide"))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &guide.contents[0] else {
        panic!("expected text resource");
    };
    assert!(text.contains("## Discovery"));
    assert!(text.contains("## MCP server"));

    let capabilities = client
        .read_resource(ReadResourceRequestParams::new("nod://capabilities"))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &capabilities.contents[0] else {
        panic!("expected text resource");
    };
    let catalog: Value = serde_json::from_str(text).unwrap();
    assert_eq!(catalog.as_array().unwrap().len(), 69);
    assert_eq!(catalog[0]["id"], "capabilities_list");

    let error = client
        .read_resource(ReadResourceRequestParams::new("nod://missing"))
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::McpError(_)));

    let templates = client.list_resource_templates(None).await.unwrap();
    assert!(templates.resource_templates.is_empty());

    client.cancel().await.unwrap();
    daemon.abort();
}

#[derive(Clone, Default)]
struct ProgressRecorder {
    notifications: Arc<Mutex<Vec<ProgressNotificationParam>>>,
}

impl ClientHandler for ProgressRecorder {
    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        self.notifications.lock().unwrap().push(params);
        std::future::ready(())
    }
}

#[tokio::test]
async fn mcp_loads_policy_from_flake_root_from_a_foreign_broken_cwd() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    let foreign = dir.path().join("foreign");
    std::fs::create_dir_all(&flake).unwrap();
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join(".nod.toml"), "this is not valid toml [[[").unwrap();
    std::fs::write(
        flake.join(".nod.toml"),
        "[defaults]\npolicy = \"policy.toml\"\n",
    )
    .unwrap();
    std::fs::write(
        flake.join("policy.toml"),
        "version = 1\ndefault = \"allow\"\n\n[[rules]]\nid = \"deny-audit\"\nactors = [\"*\"]\ncapabilities = [\"audit_list\"]\neffect = \"deny\"\n",
    )
    .unwrap();

    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"));
    command
        .args(["mcp", "--flake", flake.to_str().unwrap()])
        .current_dir(&foreign);
    let (transport, _stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let client = ().serve(transport).await.expect("MCP client connects");
    let result = client
        .call_tool(CallToolRequestParams::new("audit_list").with_arguments(JsonObject::new()))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let envelope = structured(&result);
    assert_eq!(envelope["error"]["kind"], "refused", "{envelope}");
    assert_eq!(envelope["error"]["code"], "policy.denied", "{envelope}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_rejects_caller_supplied_state_dir_in_sync_input() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"));
    command
        .args(["mcp", "--flake", flake.to_str().unwrap()])
        .env("NOD_STATE_DIR", &state_dir);
    let (transport, _stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let client = ().serve(transport).await.expect("MCP client connects");
    let result = client
        .call_tool(
            CallToolRequestParams::new("sync_plan").with_arguments(args_map(&[
                ("scope", json!({ "all": true })),
                ("state_dir", json!("/tmp/caller-state")),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let envelope = structured(&result);
    assert_eq!(envelope["error"]["kind"], "invalid_input", "{envelope}");
    assert_eq!(envelope["error"]["code"], "invalid_input", "{envelope}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_emits_progress_notifications_for_operation_events() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let provider = flake.join("fake-provider.sh");
    std::fs::write(
        &provider,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"protocol"'*)
      echo '{"provider":"fake","version":"0.1.0","protocol":2,"kinds":[],"ownership":"marker","settings_schema":{}}'
      ;;
    *'"op":"observe"'*)
      echo '{"resources":[],"conditions":[]}'
      ;;
    *'"op":"plan"'*)
      echo '{"changes":[],"conditions":[]}'
      ;;
  esac
done
"#,
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&provider).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&provider, permissions).unwrap();
    std::fs::write(
        flake.join("desired.json"),
        json!({"resources": []}).to_string(),
    )
    .unwrap();
    std::fs::write(
        flake.join(".nod.toml"),
        "[integrations.fake]\ncommand = \"fake-provider.sh\"\ndesired = \"desired.json\"\n",
    )
    .unwrap();

    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"));
    command
        .args(["mcp", "--flake", flake.to_str().unwrap()])
        .env("NOD_STATE_DIR", &state_dir);
    let (transport, _stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let recorder = ProgressRecorder::default();
    let notifications = recorder.notifications.clone();
    let client = recorder
        .serve(transport)
        .await
        .expect("MCP client connects");

    let token = ProgressToken(NumberOrString::String("progress-1".into()));
    let mut params = CallToolRequestParams::new("integration_plan")
        .with_arguments(args_map(&[("integration", json!("fake"))]));
    params.meta = Some(RequestMetaObject::with_progress_token(token.clone()));
    let result = client.call_tool(params).await.unwrap();
    let envelope = structured(&result);
    assert_eq!(result.is_error, Some(false), "envelope: {envelope}");
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["operation"], "integration_plan");
    assert_eq!(envelope["data"]["integration"], "fake");

    let mut received = Vec::new();
    for _ in 0..200 {
        received = notifications.lock().unwrap().clone();
        if received.iter().any(|item| {
            item.message
                .as_deref()
                .is_some_and(|m| m.contains("operation_finished"))
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!received.is_empty(), "expected progress notifications");
    let progress_token = received[0].progress_token.clone();
    assert!(
        received
            .iter()
            .all(|item| item.progress_token == progress_token),
        "received: {received:?} expected token: {progress_token:?}"
    );
    let mut last_progress = 0.0;
    for item in &received {
        assert!(
            item.progress.is_finite() && item.progress > last_progress,
            "progress must strictly increase: {received:?}"
        );
        last_progress = item.progress;
    }
    let messages: Vec<String> = received
        .iter()
        .filter_map(|item| item.message.clone())
        .collect();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("operation_started integration_plan")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("operation_progress integration_plan")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("operation_finished integration_plan ok=true")),
        "{messages:?}"
    );

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_read_only_filters_tools_and_rejects_mutations() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let socket = dir.path().join("daemon.sock");
    let daemon = spawn_fake_daemon(socket.clone()).await;
    let client = spawn_client(&flake, true).await;

    let tools = client.list_tools(None).await.unwrap();
    assert_eq!(tools.tools.len(), 35);
    assert!(tools
        .tools
        .iter()
        .all(|tool| tool.annotations.as_ref().unwrap().read_only_hint == Some(true)));
    for absent in [
        "deploy_apply",
        "rollback_apply",
        "sync_apply",
        "sync_rollback",
        "integration_apply",
        "integration_rollback",
        "daemon_trigger",
        "daemon_pause",
        "daemon_resume",
        "daemon_reload",
        "daemon_drain",
    ] {
        assert!(
            !tools.tools.iter().any(|tool| tool.name == absent),
            "{absent} must be omitted in read-only mode"
        );
    }
    for present in [
        "fleet_status",
        "fleet_plan",
        "fleet_diff",
        "fleet_drift",
        "sync_status",
        "sync_plan",
        "daemon_status",
        "daemon_metrics",
        "daemon_fleet_status",
        "daemon_ownership",
        "daemon_events",
        "integration_status",
        "integration_plan",
        "integration_check",
        "audit_list",
    ] {
        assert!(
            tools.tools.iter().any(|tool| tool.name == present),
            "{present} must be present in read-only mode"
        );
    }

    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_trigger")
                .with_arguments(args_map(&[("socket", json!(socket.to_str().unwrap()))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let envelope = structured(&result);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["operation"], "daemon_trigger");
    assert_eq!(envelope["error"]["kind"], "refused");
    assert_eq!(envelope["error"]["code"], "mcp.read_only");
    assert_eq!(envelope["error"]["retryable"], false);

    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_status")
                .with_arguments(args_map(&[("socket", json!(socket.to_str().unwrap()))])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    assert_eq!(structured(&result)["ok"], true);

    client.cancel().await.unwrap();
    daemon.abort();
}

#[tokio::test]
async fn mcp_raw_stdio_negotiates_legacy_and_discover_and_stays_clean() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();

    // Legacy initialize over raw JSON-RPC, with debug logs enabled on stderr.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(["mcp", "--flake", flake.to_str().unwrap()])
        .env("RUST_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "raw-test", "version": "0.1.0" }
        }
    });
    stdin
        .write_all(format!("{}\n", serde_json::to_string(&initialize).unwrap()).as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(response["result"]["serverInfo"]["name"], "nod");
    assert!(response["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("nod://guide"));
    assert!(response["result"]["capabilities"]["tools"].is_object());
    assert!(response["result"]["capabilities"]["resources"].is_object());

    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let tools_request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });
    stdin
        .write_all(format!("{}\n", serde_json::to_string(&tools_request).unwrap()).as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["id"], 2);
    assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 67);
    // Every stdout line was a complete JSON-RPC document (the raw parse above
    // succeeded) and no logs leaked into it.
    assert!(line.trim_start().starts_with('{'));

    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use tokio::io::AsyncReadExt;
        let _ = pipe.read_to_string(&mut stderr).await;
    }
    let _ = stderr;

    // server/discover (2026-07-28 lifecycle) advertises both supported versions.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(["mcp", "--flake", flake.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let discover = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "raw-test", "version": "0.1.0" },
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    stdin
        .write_all(format!("{}\n", serde_json::to_string(&discover).unwrap()).as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["id"], 1);
    let supported = response["result"]["supportedVersions"].as_array().unwrap();
    assert!(supported.iter().any(|value| value == "2026-07-28"));
    assert!(supported.iter().any(|value| value == "2025-11-25"));
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;

    // EOF before initialize exits cleanly with empty stdout.
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(["mcp", "--flake", flake.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());

    // --json is rejected for mcp.
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(["--json", "mcp", "--flake", flake.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["operation"], "mcp");
    assert_eq!(envelope["error"]["code"], "invalid_input");
}

#[tokio::test]
async fn mcp_supports_2026_discover_lifecycle() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"));
    command.args(["mcp", "--flake", flake.to_str().unwrap()]);
    let (transport, _stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let client = ()
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("2026 discover client connects");
    let info = client.peer_info().expect("server info");
    assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
    let tools = client.list_tools(None).await.unwrap();
    assert_eq!(tools.tools.len(), 67);
    let result = client
        .call_tool(
            CallToolRequestParams::new("daemon_status").with_arguments(args_map(&[(
                "socket",
                json!(dir.path().join("missing.sock").to_str().unwrap()),
            )])),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(structured(&result)["error"]["code"], "daemon.unavailable");
    client.cancel().await.unwrap();
}

#[test]
fn protocol_types_are_constructible_for_contract_tests() {
    // Keep the protocol imports exercised in this integration test target.
    let _ = Event::DaemonPaused {};
    let _ = RequestId::Number(1);
    let _ = nod::infrastructure::control::protocol::Frame::Eof;
    let _ = JsonObject::new();
}

#[tokio::test]
async fn mcp_config_feature_gate_off_and_on_lists_without_exposing_disabled_tools() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let client = spawn_client(&flake, false).await;
    let tools = client.list_tools(None).await.unwrap();
    assert_eq!(tools.tools.len(), 67);
    assert!(!tools
        .tools
        .iter()
        .any(|tool| tool.name == "config_check" || tool.name == "config_explain"));
    let error = client
        .call_tool(
            CallToolRequestParams::new("config_explain")
                .with_arguments(args_map(&[("option", json!(["a"]))])),
        )
        .await
        .unwrap();
    assert_eq!(error.is_error, Some(true));
    assert_eq!(
        structured(&error)["error"]["code"],
        "config.feature_disabled"
    );
    let capabilities = client
        .read_resource(ReadResourceRequestParams::new("nod://capabilities"))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &capabilities.contents[0] else {
        panic!("expected text resource");
    };
    let catalog: Value = serde_json::from_str(text).unwrap();
    assert_eq!(catalog.as_array().unwrap().len(), 69);
    client.cancel().await.unwrap();

    std::fs::write(flake.join(".nod.toml"), "[config_layer]\nenabled = true\n").unwrap();
    let client = spawn_client_with_env(
        &flake,
        true,
        &[
            ("HOME", dir.path().to_str().unwrap()),
            ("NOD_STATE_DIR", dir.path().join("state").to_str().unwrap()),
        ],
    )
    .await;
    let tools = client.list_tools(None).await.unwrap();
    assert_eq!(tools.tools.len(), 38);
    let check = tools
        .tools
        .iter()
        .find(|tool| tool.name == "config_check")
        .expect("config_check exposed when enabled");
    let annotations = check.annotations.as_ref().unwrap();
    assert_eq!(annotations.read_only_hint, Some(true));
    assert_eq!(annotations.destructive_hint, Some(false));
    assert_eq!(annotations.idempotent_hint, Some(true));
    assert_eq!(annotations.open_world_hint, Some(true));
    let explain = tools
        .tools
        .iter()
        .find(|tool| tool.name == "config_explain")
        .expect("config_explain exposed when enabled");
    assert_eq!(
        explain.annotations.as_ref().unwrap().read_only_hint,
        Some(true)
    );
    assert!(
        tools.tools.iter().any(|tool| tool.name == "config_export"),
        "config_export exposed when enabled"
    );
    assert!(!tools.tools.iter().any(|tool| matches!(
        tool.name.as_ref(),
        "config_init" | "config_commit" | "config_freeze"
    )));
    let capabilities = client
        .read_resource(ReadResourceRequestParams::new("nod://capabilities"))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &capabilities.contents[0] else {
        panic!("expected text resource");
    };
    let catalog: Value = serde_json::from_str(text).unwrap();
    assert_eq!(catalog.as_array().unwrap().len(), 77);
    client.cancel().await.unwrap();
}
