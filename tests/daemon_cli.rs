//! CLI integration tests for `nod daemon` control subcommands against an
//! in-process fake JSON-RPC UDS server (ADR-048).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use nod::domain::event::{Event, EventRecord};
use nod::domain::time::from_unix_secs;
use nod::infrastructure::control::protocol::{
    closed_notification, event_notification, parse_message_line, read_frame, write_frame,
    IncomingMessage, OutgoingMessage, MAX_FRAME_BYTES,
};

/// Serialises the run-mode daemon tests: spawning several daemons in parallel
/// makes startup/drain timing contend on a loaded test host.
static RUN_DAEMON_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, Copy)]
enum FakeFollow {
    Shutdown,
    Lagged,
}

async fn spawn_fake_server(socket: PathBuf, follow: FakeFollow) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = handle_connection(stream, follow).await;
            });
        }
    })
}

async fn send_message(
    writer: &mut tokio::io::WriteHalf<UnixStream>,
    message: OutgoingMessage,
) -> std::io::Result<()> {
    let line = serde_json::to_string(&message).unwrap();
    write_frame(writer, &line).await
}

async fn handle_connection(stream: UnixStream, follow: FakeFollow) -> std::io::Result<()> {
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
        match request.method.as_str() {
            "initialize" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(
                        request.id,
                        json!({
                            "protocol_version": 1,
                            "server_version": "3.0.0",
                            "instance_id": "fake-instance",
                            "methods": [
                                "status", "events.read", "events.follow",
                                "events.unsubscribe", "trigger", "pause", "resume",
                                "reload", "drain", "ping"
                            ]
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
            "trigger" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, json!({ "outcome": "started" })),
                )
                .await?;
            }
            "pause" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, json!({ "paused": true })),
                )
                .await?;
            }
            "resume" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, json!({ "paused": false })),
                )
                .await?;
            }
            "reload" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, json!({ "providers": 2 })),
                )
                .await?;
            }
            "drain" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, json!({ "draining": true })),
                )
                .await?;
            }
            "ping" => {
                send_message(&mut writer, OutgoingMessage::success(request.id, json!({}))).await?;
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
            "events.follow" => {
                send_message(
                    &mut writer,
                    OutgoingMessage::success(request.id, json!({ "subscription_id": "sub-1" })),
                )
                .await?;
                let record = EventRecord {
                    instance_id: "fake-instance".to_string(),
                    seq: 1,
                    at: from_unix_secs(1_700_000_000),
                    event: Event::DaemonPaused {},
                };
                send_message(&mut writer, event_notification("sub-1", record)).await?;
                let reason = match follow {
                    FakeFollow::Shutdown => "shutdown",
                    FakeFollow::Lagged => "lagged",
                };
                send_message(&mut writer, closed_notification("sub-1", reason)).await?;
                let _ = writer.flush().await;
                return Ok(());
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

fn snapshot_json() -> Value {
    json!({
        "schema_version": 1,
        "instance_id": "fake-instance",
        "pid": 4242,
        "version": "3.0.0",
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
        "providers": [],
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
            "provider_runs": 4,
            "provider_failures": 2,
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

async fn run_nod(args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(args)
        .output()
        .await
        .unwrap()
}

fn parse_stdout(output: &std::process::Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn cli_status_success_unavailable_and_unknown_host() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let server = spawn_fake_server(socket.clone(), FakeFollow::Shutdown).await;
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();

    let output = run_nod(&[
        "--json",
        "daemon",
        "status",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["operation"], "daemon_status");
    assert_eq!(lines[0]["data"]["snapshot"]["pid"], 4242);
    assert_eq!(lines[0]["data"]["snapshot"]["lifecycle"], "running");

    let missing = dir.path().join("missing.sock");
    let output = run_nod(&[
        "--json",
        "daemon",
        "status",
        "--socket",
        missing.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert_eq!(output.status.code(), Some(4));
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["ok"], false);
    assert_eq!(lines[0]["operation"], "daemon_status");
    assert_eq!(lines[0]["error"]["code"], "daemon.unavailable");
    assert_eq!(lines[0]["error"]["kind"], "unavailable");

    // Unknown host needs fleet discovery; a fake nix returns an empty fleet.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_nix = bin.join("nix");
    std::fs::write(
        &fake_nix,
        "#!/bin/sh\ncase \"$*\" in\n  *builtins.attrNames*) echo '[]' ;;\n  *) echo '{}' ;;\nesac\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_nix, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "daemon",
            "status",
            "--host",
            "ghost-01",
            "--socket",
            socket.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["ok"], false);
    assert_eq!(lines[0]["error"]["code"], "scope.unknown_host");
    assert_eq!(lines[0]["error"]["kind"], "not_found");

    server.abort();
}

#[tokio::test]
async fn cli_metrics_renders_json_and_prometheus() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let server = spawn_fake_server(socket.clone(), FakeFollow::Shutdown).await;
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let socket_str = socket.to_str().unwrap();
    let flake_str = flake.to_str().unwrap();

    let output = run_nod(&[
        "--json", "daemon", "metrics", "--socket", socket_str, "--flake", flake_str,
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["operation"], "daemon_metrics");
    assert_eq!(lines[0]["data"]["metrics"]["cycles_started"], 3);
    assert_eq!(lines[0]["data"]["metrics"]["events_emitted"], 42);
    assert_eq!(lines[0]["data"]["metrics"]["last_cycle_duration_ms"], 250);

    let output = run_nod(&[
        "daemon",
        "metrics",
        "--format",
        "prometheus",
        "--socket",
        socket_str,
        "--flake",
        flake_str,
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("nod_cycles_started_total 3"), "{text}");
    assert!(text.contains("nod_hosts_deployed_total 2"), "{text}");
    assert!(text.contains("nod_provider_failures_total 2"), "{text}");
    assert!(text.contains("nod_gate_checks_total 5"), "{text}");
    assert!(text.contains("nod_events_emitted_total 42"), "{text}");
    assert!(text.contains("nod_last_cycle_duration_ms 250"), "{text}");
    assert!(text.contains("nod_uptime_seconds 99"), "{text}");

    let output = run_nod(&[
        "daemon", "metrics", "--format", "json", "--socket", socket_str, "--flake", flake_str,
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["operation"], "daemon_metrics");
    assert_eq!(lines[0]["data"]["metrics"]["cycles_started"], 3);

    server.abort();
}

#[tokio::test]
async fn cli_control_envelopes_and_events_follow_stream() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let server = spawn_fake_server(socket.clone(), FakeFollow::Shutdown).await;
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let socket_str = socket.to_str().unwrap();
    let flake_str = flake.to_str().unwrap();

    let output = run_nod(&[
        "--json", "daemon", "trigger", "--socket", socket_str, "--flake", flake_str,
    ])
    .await;
    assert!(output.status.success());
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["operation"], "daemon_trigger");
    assert_eq!(lines[0]["data"]["outcome"], "started");

    let output = run_nod(&[
        "--json", "daemon", "pause", "--socket", socket_str, "--flake", flake_str,
    ])
    .await;
    assert!(output.status.success());
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["operation"], "daemon_pause");
    assert_eq!(lines[0]["data"]["paused"], true);

    let output = run_nod(&[
        "--json-stream",
        "daemon",
        "events",
        "--follow",
        "--socket",
        socket_str,
        "--flake",
        flake_str,
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    assert!(!lines.is_empty());
    assert!(lines.iter().all(|line| line["type"] == "event"));
    assert_eq!(lines[0]["record"]["seq"], 1);
    assert_eq!(lines[0]["record"]["event"]["type"], "daemon_paused");

    let output = run_nod(&[
        "--json", "daemon", "events", "--follow", "--socket", socket_str, "--flake", flake_str,
    ])
    .await;
    assert_eq!(output.status.code(), Some(2));
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["ok"], false);
    assert_eq!(lines[0]["operation"], "daemon_events");
    assert_eq!(lines[0]["error"]["code"], "invalid_input");

    let output = run_nod(&[
        "--json", "daemon", "events", "--socket", socket_str, "--flake", flake_str,
    ])
    .await;
    assert!(output.status.success());
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["operation"], "daemon_events");
    assert_eq!(lines[0]["data"]["records"], json!([]));

    server.abort();
}

async fn spawn_run_daemon() -> (tempfile::TempDir, PathBuf, PathBuf, tokio::process::Child) {
    spawn_run_daemon_with(None).await
}

async fn spawn_run_daemon_with(
    node_config: Option<&Path>,
) -> (tempfile::TempDir, PathBuf, PathBuf, tokio::process::Child) {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("run.sock");
    let state_dir = dir.path().join("state");
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&flake).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_nix = bin.join("nix");
    std::fs::write(
        &fake_nix,
        "#!/bin/sh\ncase \"$*\" in\n  *builtins.attrNames*) echo '[]' ;;\n  *) echo '{}' ;;\nesac\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_nix, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut args = vec![
        "daemon".to_string(),
        "--flake".to_string(),
        flake.to_str().unwrap().to_string(),
        "--state-dir".to_string(),
        state_dir.to_str().unwrap().to_string(),
        "--socket".to_string(),
        socket.to_str().unwrap().to_string(),
        "--interval".to_string(),
        "60".to_string(),
        "--gate-interval".to_string(),
        "0".to_string(),
    ];
    if let Some(path) = node_config {
        args.push("--node-config".to_string());
        args.push(path.to_str().unwrap().to_string());
    }
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(&args)
        .env("PATH", path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    (dir, socket, flake, child)
}

async fn wait_run_daemon_ready(socket: &Path, flake: &Path) {
    for _ in 0..200 {
        if socket.exists() {
            let output = run_nod(&[
                "--json",
                "daemon",
                "status",
                "--socket",
                socket.to_str().unwrap(),
                "--flake",
                flake.to_str().unwrap(),
            ])
            .await;
            if output.status.success() {
                let lines = parse_stdout(&output);
                if lines[0]["data"]["snapshot"]["lifecycle"] == "running"
                    && lines[0]["data"]["snapshot"]["activity"]["kind"] == "idle"
                {
                    return;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("daemon did not start serving status");
}

#[tokio::test]
async fn cli_run_mode_node_config_advertises_node_descriptor() {
    let _guard = RUN_DAEMON_LOCK.lock().await;
    let dir = tempdir().unwrap();
    let node_config = dir.path().join("node.toml");
    let key_path = dir.path().join("private/node.key");
    let raw_node_config = r#"
labels = { region = "eu" }
tags = ["prod"]
roles = ["executor"]

[identity]
key_path = "PLACEHOLDER"

[trust]
tenant = "acme"
trust_domain = "default"

[capabilities]
enabled = ["exec.status", "transport.iroh"]

[transport.iroh]
enabled = true
"#
    .replace("PLACEHOLDER", key_path.to_str().unwrap());
    std::fs::write(&node_config, raw_node_config).unwrap();
    let (_dir, socket, flake, mut child) = spawn_run_daemon_with(Some(&node_config)).await;
    wait_run_daemon_ready(&socket, &flake).await;

    let output = run_nod(&[
        "--json",
        "daemon",
        "status",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    let descriptor = &lines[0]["data"]["snapshot"]["node_descriptor"];
    let node_id = descriptor["node_id"].as_str().unwrap();
    assert_eq!(node_id.len(), 64);
    assert!(node_id.chars().all(|c| c.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_eq!(descriptor["tenant"], "acme");
    assert_eq!(descriptor["trust_domain"], "default");
    assert_eq!(descriptor["labels"]["region"], "eu");
    assert_eq!(descriptor["tags"], json!(["prod"]));
    assert_eq!(descriptor["roles"], json!(["executor"]));
    assert_eq!(descriptor["protocol_versions"], json!(["nod-node/1"]));
    let capabilities: Vec<&str> = descriptor["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(capabilities, vec!["exec.status", "transport.iroh"]);
    let transports = descriptor["transports"]
        .as_array()
        .expect("transport descriptor list");
    assert_eq!(transports.len(), 1);
    assert_eq!(transports[0]["transport"], "iroh");
    assert_eq!(transports[0]["ready"], true);
    assert_eq!(transports[0]["relay_mode"], "direct_only");
    assert!(transports[0]["address"]
        .as_str()
        .expect("Iroh endpoint ticket")
        .starts_with("nod-iroh:v1:"));

    let output = run_nod(&[
        "--json",
        "daemon",
        "drain",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(output.status.success());
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("daemon did not exit after drain")
        .unwrap();
    assert!(status.success(), "daemon exited with {status:?}");
}

#[tokio::test]
async fn cli_run_mode_serves_control_and_removes_socket_on_drain() {
    let _guard = RUN_DAEMON_LOCK.lock().await;
    let (_dir, socket, flake, mut child) = spawn_run_daemon().await;
    wait_run_daemon_ready(&socket, &flake).await;

    let output = run_nod(&[
        "--json",
        "daemon",
        "drain",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("daemon did not exit after drain")
        .unwrap();
    assert!(status.success(), "daemon exited with {status:?}");
    assert!(!socket.exists(), "socket must be removed on clean exit");
}

#[tokio::test]
async fn cli_run_mode_event_notify_captures_event_records() {
    let _guard = RUN_DAEMON_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let socket = dir.path().join("run.sock");
    let state_dir = dir.path().join("state");
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&flake).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_nix = bin.join("nix");
    std::fs::write(
        &fake_nix,
        "#!/bin/sh\ncase \"$*\" in\n  *builtins.attrNames*) echo '[]' ;;\n  *) echo '{}' ;;\nesac\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_nix, std::fs::Permissions::from_mode(0o755)).unwrap();
    let capture = dir.path().join("events.jsonl");
    let hook = dir.path().join("capture.sh");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ncat >> '{}'\n", capture.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "daemon",
            "--flake",
            flake.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--interval",
            "60",
            "--gate-interval",
            "0",
            "--event-notify",
            hook.to_str().unwrap(),
        ])
        .env("PATH", path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_run_daemon_ready(&socket, &flake).await;

    let output = run_nod(&[
        "--json",
        "daemon",
        "pause",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(output.status.success());
    let output = run_nod(&[
        "--json",
        "daemon",
        "resume",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(output.status.success());

    let mut captured = String::new();
    for _ in 0..200 {
        captured = std::fs::read_to_string(&capture).unwrap_or_default();
        if captured.contains("\"daemon_paused\"") && captured.contains("\"daemon_resumed\"") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let records: Vec<Value> = captured
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<&str> = records
        .iter()
        .map(|record| record["event"]["type"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"daemon_started"), "{kinds:?}");
    assert!(kinds.contains(&"daemon_paused"), "{kinds:?}");
    assert!(kinds.contains(&"daemon_resumed"), "{kinds:?}");

    let output = run_nod(&[
        "--json",
        "daemon",
        "drain",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert!(output.status.success());
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("daemon did not exit after drain")
        .unwrap();
    assert!(status.success(), "daemon exited with {status:?}");
    let captured = std::fs::read_to_string(&capture).unwrap_or_default();
    assert!(
        captured.contains("\"daemon_stopped\""),
        "event notify must receive daemon_stopped: {captured}"
    );
}

#[tokio::test]
async fn cli_run_mode_drains_on_sigterm() {
    let _guard = RUN_DAEMON_LOCK.lock().await;
    let (_dir, socket, flake, mut child) = spawn_run_daemon().await;
    wait_run_daemon_ready(&socket, &flake).await;
    let pid = child.id().expect("daemon pid") as i32;
    #[cfg(unix)]
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("daemon did not exit after SIGTERM")
        .unwrap();
    assert!(status.success(), "daemon exited with {status:?}");
    assert!(!socket.exists(), "socket must be removed after SIGTERM");
}

#[tokio::test]
async fn cli_events_follow_lagged_emits_error_envelope() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let server = spawn_fake_server(socket.clone(), FakeFollow::Lagged).await;
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();

    let output = run_nod(&[
        "--json-stream",
        "daemon",
        "events",
        "--follow",
        "--socket",
        socket.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
    ])
    .await;
    assert_eq!(output.status.code(), Some(4));
    let lines = parse_stdout(&output);
    assert!(lines.len() >= 2);
    let event = &lines[0];
    assert_eq!(event["type"], "event");
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["ok"], false);
    assert_eq!(result["operation"], "daemon_events");
    assert_eq!(result["error"]["code"], "daemon.subscription_lagged");
    assert_eq!(result["error"]["kind"], "unavailable");
    assert_eq!(result["error"]["retryable"], true);

    server.abort();
}

#[tokio::test]
async fn cli_remote_host_uses_ssh_bridge_and_classifies_failures() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_nix = bin.join("nix");
    std::fs::write(
        &fake_nix,
        r##"#!/bin/sh
case "$*" in
  *builtins.attrNames*) echo '[]' ;;
  *'#nodTargets'*) echo '{}' ;;
  *) echo '{"web-01":{"targetHost":"10.0.0.5","role":"server","tags":[],"user":null,"port":null,"closureAttr":"#nixosConfigurations.web-01.config.system.build.toplevel","nod":null}}' ;;
esac
exit 0
"##,
    )
    .unwrap();
    let fake_ssh = bin.join("ssh");
    let args_file = dir.path().join("ssh-args.txt");
    std::fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\necho 'Permission denied (publickey).' >&2\nexit 255\n",
            args_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [&fake_nix, &fake_ssh] {
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "daemon",
            "status",
            "--host",
            "web-01",
            "--socket",
            "/run/nod/daemon.sock",
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["ok"], false);
    assert_eq!(lines[0]["error"]["kind"], "auth");
    assert_eq!(lines[0]["error"]["code"], "control.unauthorized");
    let args = std::fs::read_to_string(&args_file).unwrap();
    assert!(args.contains("-T"), "argv: {args}");
    assert!(args.contains("BatchMode=yes"), "argv: {args}");
    assert!(args.contains("root@10.0.0.5"), "argv: {args}");
    assert!(
        args.contains("nod daemon bridge --socket '/run/nod/daemon.sock'"),
        "argv: {args}"
    );

    std::fs::write(
        &fake_ssh,
        "#!/bin/sh\necho 'ssh: connect to host web-01 port 22: Connection refused' >&2\nexit 255\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "daemon",
            "status",
            "--host",
            "web-01",
            "--socket",
            "/run/nod/daemon.sock",
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["error"]["kind"], "unavailable");
    assert_eq!(lines[0]["error"]["code"], "daemon.unavailable");
}

#[tokio::test]
async fn cli_fleet_status_filters_disabled_hosts_and_uses_configured_sockets() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let args_file = dir.path().join("ssh-args.txt");
    let fake_nix = bin.join("nix");
    let nod = serde_json::json!({
        "enable": true,
        "targetHost": "10.0.0.5",
        "role": "server",
        "tags": [],
        "ssh": {},
        "build": {},
        "rollout": {},
        "healthChecks": {"systemd": {}},
        "hooks": {},
        "daemon": {"enable": true, "socket": "/run/nod/web.sock"}
    });
    let nod_disabled = serde_json::json!({
        "enable": true,
        "targetHost": "10.0.0.6",
        "role": "server",
        "tags": [],
        "ssh": {},
        "build": {},
        "rollout": {},
        "healthChecks": {"systemd": {}},
        "hooks": {},
        "daemon": {"enable": false, "socket": "/run/nod/disabled.sock"}
    });
    let fleet = serde_json::json!({
        "web-01": {
            "targetHost": "10.0.0.5",
            "role": "server",
            "tags": [],
            "closureAttr": "#nixosConfigurations.web-01.config.system.build.toplevel",
            "nod": nod
        },
        "web-02": {
            "targetHost": "10.0.0.6",
            "role": "server",
            "tags": [],
            "closureAttr": "#nixosConfigurations.web-02.config.system.build.toplevel",
            "nod": nod_disabled
        }
    })
    .to_string();
    std::fs::write(
        &fake_nix,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *builtins.attrNames*) echo '[]' ;;\n  *'#nodTargets'*) echo '{{}}' ;;\n  *) printf '%s' '{}' ;;\nesac\nexit 0\n",
            fleet.replace('\'', "'\\''")
        ),
    )
    .unwrap();
    let fake_ssh = bin.join("ssh");
    std::fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho 'ssh: connect to host web-01 port 22: Connection refused' >&2\nexit 255\n",
            args_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [&fake_nix, &fake_ssh] {
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "daemon",
            "status",
            "--all",
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["operation"], "daemon_fleet_status");
    let daemons = lines[0]["data"]["daemons"].as_array().unwrap();
    assert_eq!(daemons.len(), 1, "disabled host must not be queried");
    assert_eq!(daemons[0]["host"], "web-01");
    assert_eq!(daemons[0]["socket"], "/run/nod/web.sock");
    assert_eq!(daemons[0]["result"]["error"]["code"], "daemon.unavailable");
    let args = std::fs::read_to_string(&args_file).unwrap();
    assert!(
        args.contains("nod daemon bridge --socket '/run/nod/web.sock'"),
        "argv: {args}"
    );
    assert!(!args.contains("web-02"), "argv: {args}");

    std::fs::write(&args_file, "").unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "daemon",
            "status",
            "--host",
            "web-01",
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let lines = parse_stdout(&output);
    assert_eq!(lines[0]["error"]["code"], "daemon.unavailable");
    let args = std::fs::read_to_string(&args_file).unwrap();
    assert!(
        args.contains("nod daemon bridge --socket '/run/nod/web.sock'"),
        "argv: {args}"
    );
}

#[tokio::test]
async fn cli_daemon_ownership_reports_declarations_and_conflicts() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();

    let nod_config = |enable: bool, targets: &[&str]| {
        serde_json::json!({
            "enable": true,
            "targetHost": "10.0.0.5",
            "role": "server",
            "tags": [],
            "ssh": {},
            "build": {},
            "rollout": {},
            "healthChecks": {"systemd": {}},
            "hooks": {},
            "daemon": {
                "enable": enable,
                "socket": "/run/nod/daemon.sock",
                "targets": targets
            }
        })
    };
    let fleet = serde_json::json!({
        "alpha": {
            "targetHost": "10.0.0.5",
            "role": "server",
            "tags": [],
            "closureAttr": "#nixosConfigurations.alpha.config.system.build.toplevel",
            "nod": nod_config(true, &["web-01"])
        },
        "beta": {
            "targetHost": "10.0.0.6",
            "role": "server",
            "tags": [],
            "closureAttr": "#nixosConfigurations.beta.config.system.build.toplevel",
            "nod": nod_config(true, &["web-*"])
        },
        "gamma": {
            "targetHost": "10.0.0.7",
            "role": "server",
            "tags": [],
            "closureAttr": "#nixosConfigurations.gamma.config.system.build.toplevel",
            "nod": nod_config(false, &["web-01"])
        }
    })
    .to_string();
    let fake_nix = bin.join("nix");
    std::fs::write(
        &fake_nix,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *builtins.attrNames*) echo '[]' ;;\n  *'#nodTargets'*) echo '{{}}' ;;\n  *) printf '%s' '{}' ;;\nesac\nexit 0\n",
            fleet.replace('\'', "'\\''")
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_nix, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "daemon",
            "ownership",
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_stdout(&output);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["operation"], "daemon_ownership");
    let daemons = lines[0]["data"]["daemons"].as_array().unwrap();
    assert_eq!(daemons.len(), 3);
    assert_eq!(daemons[0]["host"], "alpha");
    assert_eq!(daemons[0]["enable"], true);
    assert_eq!(daemons[0]["scope"]["targets"], json!(["web-01"]));
    assert_eq!(daemons[2]["host"], "gamma");
    assert_eq!(daemons[2]["enable"], false);
    let conflicts = lines[0]["data"]["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0]["hosts"], json!(["alpha", "beta"]));
    assert!(conflicts[0]["reason"]
        .as_str()
        .unwrap()
        .contains("may overlap"));

    let human = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args(["daemon", "ownership", "--flake", flake.to_str().unwrap()])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert!(
        human.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("alpha"), "stdout: {text}");
    assert!(text.contains("alpha <-> beta"), "stdout: {text}");
}

#[tokio::test]
async fn cli_run_mode_refuses_scope_mismatch_and_cleans_up_socket() {
    let _guard = RUN_DAEMON_LOCK.lock().await;
    let dir = tempdir().unwrap();
    let socket = dir.path().join("run.sock");
    let state_dir = dir.path().join("state");
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&flake).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();

    let local = hostname::get().unwrap().to_string_lossy().to_string();
    let nod = serde_json::json!({
        "enable": true,
        "targetHost": "127.0.0.1",
        "role": "server",
        "tags": [],
        "ssh": {},
        "build": {},
        "rollout": {},
        "healthChecks": {"systemd": {}},
        "hooks": {},
        "daemon": {
            "enable": true,
            "socket": "/run/nod/daemon.sock",
            "targets": ["declared"]
        }
    });
    let mut hosts = serde_json::Map::new();
    hosts.insert(
        local,
        serde_json::json!({
            "targetHost": "127.0.0.1",
            "role": "server",
            "tags": [],
            "closureAttr": "#nixosConfigurations.local.config.system.build.toplevel",
            "nod": nod
        }),
    );
    let fleet = serde_json::Value::Object(hosts).to_string();
    let fake_nix = bin.join("nix");
    std::fs::write(
        &fake_nix,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *builtins.attrNames*) echo '[]' ;;\n  *'#nodTargets'*) echo '{{}}' ;;\n  *) printf '%s' '{}' ;;\nesac\nexit 0\n",
            fleet.replace('\'', "'\\''")
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_nix, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "daemon",
            "--flake",
            flake.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--interval",
            "60",
            "--gate-interval",
            "0",
            "--target",
            "runtime",
        ])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(3),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("declared daemon scope"), "stderr: {stderr}");
    assert!(!socket.exists(), "socket must be removed after refusal");
    let journal = std::fs::read_to_string(state_dir.join("shared/events.jsonl")).unwrap();
    assert!(journal.contains("\"daemon_stopped\""), "journal: {journal}");
    assert!(
        !journal.contains("\"daemon_started\""),
        "journal: {journal}"
    );
}
