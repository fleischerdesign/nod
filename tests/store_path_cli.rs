//! End-to-end core store-path distribution test: `nod store serve` publishes a
//! closure in shared state, a daemon reloads it and serves over real Iroh with
//! `[cache]` and `[artifacts]` disabled, and `nod store pull` delta-pulls it
//! into a separate custom Nix store.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nod::domain::identity::NodeKeypair;
use nod::domain::ports::identity::NodeKeyStorePort;
use nod::infrastructure::identity_store::FileNodeKeyStore;
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::net::UnixStream;

fn nod_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nod")
}

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn run_nix(command: &mut Command) -> String {
    let output = command
        .env("NIX_CONFIG", "build-users-group =")
        .output()
        .expect("nix command runs");
    assert!(
        output.status.success(),
        "command failed: {command:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn stdout_json(output: &std::process::Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "no stdout; stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    serde_json::from_str(line).unwrap_or_else(|error| {
        panic!(
            "invalid JSON output: {error}\nstdout: {text}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn run_nod(args: &[&str], cwd: &Path) -> std::process::Output {
    run_nod_with_socket(args, cwd, &cwd.join("no-daemon.sock"))
}

fn run_nod_with_socket(args: &[&str], cwd: &Path, socket: &Path) -> std::process::Output {
    Command::new(nod_bin())
        .args(args)
        .current_dir(cwd)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .env_remove("NOD_STATE_DIR")
        .env("NOD_DAEMON_SOCKET", socket)
        .env("NIX_CONFIG", "build-users-group =")
        .output()
        .expect("nod binary runs")
}

struct Fixture {
    source_store: PathBuf,
    target_store: PathBuf,
    root: String,
    source_key_path: PathBuf,
    target_key_path: PathBuf,
    target2_key_path: PathBuf,
    source_id: String,
    target_id: String,
    target2_id: String,
}

fn fixture(temp: &tempfile::TempDir) -> Fixture {
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    std::fs::create_dir_all(&source_store).unwrap();
    std::fs::create_dir_all(&target_store).unwrap();
    let base_file = temp.path().join("base.txt");
    std::fs::write(&base_file, b"store path cli fixture base content\n").unwrap();
    let base = run_nix(
        Command::new("nix-store")
            .arg("--store")
            .arg(&source_store)
            .arg("--add")
            .arg(&base_file),
    );
    let refs_file = temp.path().join("refs.json");
    std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let root_file = temp.path().join("root.txt");
    std::fs::write(&root_file, b"store path cli fixture root content\n").unwrap();
    let root = run_nix(
        Command::new("nix")
            .arg("store")
            .arg("add-path")
            .arg("--store")
            .arg(&source_store)
            .arg("--references-list-json")
            .arg(&refs_file)
            .arg("--name")
            .arg("nod-cli-store-path-fixture")
            .arg(&root_file),
    );
    let source_key = NodeKeypair::from_secret_bytes([11; 32]);
    let target_key = NodeKeypair::from_secret_bytes([12; 32]);
    let target2_key = NodeKeypair::from_secret_bytes([13; 32]);
    let source_key_path = temp.path().join("source.key");
    let target_key_path = temp.path().join("target.key");
    let target2_key_path = temp.path().join("target2.key");
    FileNodeKeyStore::new(&source_key_path)
        .store_atomic(&source_key)
        .unwrap();
    FileNodeKeyStore::new(&target_key_path)
        .store_atomic(&target_key)
        .unwrap();
    FileNodeKeyStore::new(&target2_key_path)
        .store_atomic(&target2_key)
        .unwrap();
    Fixture {
        source_store,
        target_store,
        root,
        source_key_path,
        target_key_path,
        target2_key_path,
        source_id: source_key.node_id().to_hex(),
        target_id: target_key.node_id().to_hex(),
        target2_id: target2_key.node_id().to_hex(),
    }
}

fn write_node_configs(
    base: &Path,
    fixture: &Fixture,
) -> (
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    let flake = base.join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    std::fs::write(
        flake.join("flake.nix"),
        "{ inputs = {}; outputs = { self }: { nixosConfigurations = {}; }; }\n",
    )
    .unwrap();
    let source_state = base.join("source-state");
    let target_state = base.join("target-state");
    let source_config = base.join("source.toml");
    std::fs::write(
        &source_config,
        format!(
            r#"
[identity]
key_path = "{}"

[trust]
tenant = "acme"
trust_domain = "default"

[state]
root = "{}"

[capabilities]
enabled = ["exec.status", "store.serve"]

[transport.iroh]
enabled = true
relay_mode = "direct_only"
bind_addr = "127.0.0.1"
ipv4 = true
ipv6 = false
port = 0

[store]
nix_store_root = "{}"

[store.serve]
enabled = true
serve_paths = []

[store.trust]
require_nix_signatures = false

[store.staging]
cleanup_interval_secs = 1

[peers.target]
node_id = "{}"
store_serve = true
expected_capabilities = ["store.pull"]

[peers.target2]
node_id = "{}"
store_serve = true
expected_capabilities = ["store.pull"]
"#,
            fixture.source_key_path.display(),
            source_state.display(),
            fixture.source_store.display(),
            fixture.target_id,
            fixture.target2_id,
        ),
    )
    .unwrap();
    let target_config = base.join("target.toml");
    std::fs::write(
        &target_config,
        format!(
            r#"
[identity]
key_path = "{}"

[trust]
tenant = "acme"
trust_domain = "default"

[state]
root = "{}"

[capabilities]
enabled = ["exec.status", "store.pull"]

[transport.iroh]
enabled = true
relay_mode = "direct_only"
bind_addr = "127.0.0.1"
ipv4 = true
ipv6 = false
port = 0

[store]
nix_store_root = "{}"

[store.trust]
trusted_nodes = ["{}"]
require_nix_signatures = false
"#,
            fixture.target_key_path.display(),
            target_state.display(),
            fixture.target_store.display(),
            fixture.source_id,
        ),
    )
    .unwrap();
    let target2_config = base.join("target2.toml");
    let target2_store = base.join("target2-store");
    std::fs::create_dir_all(&target2_store).unwrap();
    let target2_state = base.join("target2-state");
    std::fs::write(
        &target2_config,
        format!(
            r#"
[identity]
key_path = "{}"

[trust]
tenant = "acme"
trust_domain = "default"

[state]
root = "{}"

[capabilities]
enabled = ["exec.status", "store.pull"]

[transport.iroh]
enabled = true
relay_mode = "direct_only"
bind_addr = "127.0.0.1"
ipv4 = true
ipv6 = false
port = 0

[store]
nix_store_root = "{}"

[store.trust]
trusted_nodes = ["{}"]
require_nix_signatures = false
"#,
            fixture.target2_key_path.display(),
            target2_state.display(),
            target2_store.display(),
            fixture.source_id,
        ),
    )
    .unwrap();
    (
        flake,
        source_config,
        target_config,
        target2_config,
        source_state,
        target_state,
        target2_state,
    )
}

async fn wait_daemon_ready(socket: &Path, flake: &Path, cwd: &Path) -> Value {
    for _ in 0..300 {
        if socket.exists() {
            let output = Command::new(nod_bin())
                .args([
                    "--json",
                    "daemon",
                    "status",
                    "--socket",
                    socket.to_str().unwrap(),
                    "--flake",
                    flake.to_str().unwrap(),
                ])
                .current_dir(cwd)
                .env_remove("NOD_POLICY")
                .env_remove("NOD_NODE_CONFIG")
                .env_remove("NOD_STATE_DIR")
                .env("NOD_DAEMON_SOCKET", cwd.join("no-daemon.sock"))
                .env("NIX_CONFIG", "build-users-group =")
                .output()
                .unwrap();
            if output.status.success() {
                let value = stdout_json(&output);
                let snapshot = &value["data"]["snapshot"];
                if snapshot["lifecycle"] == "running" && snapshot["activity"]["kind"] == "idle" {
                    return value;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("daemon did not become ready");
}

async fn control_request(socket: &Path, method: &str, params: Value) -> Value {
    use nod::infrastructure::control::protocol::{
        encode_request, read_frame, write_frame, Frame, RequestId, MAX_FRAME_BYTES,
    };
    let stream = UnixStream::connect(socket).await.unwrap();
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let initialize = encode_request(
        &RequestId::Number(1),
        "initialize",
        &json!({
            "protocol_version": 1,
            "client": {"name": "store-path-cli-test", "version": "0.1"}
        }),
    )
    .unwrap();
    write_frame(&mut write_half, &initialize).await.unwrap();
    let line = encode_request(&RequestId::Number(2), method, &params).unwrap();
    write_frame(&mut write_half, &line).await.unwrap();
    for _ in 0..16 {
        match read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap() {
            Frame::Line(bytes) => {
                let value: Value = serde_json::from_slice(&bytes).unwrap();
                if value.get("id") == Some(&json!(2)) {
                    return value;
                }
            }
            other => panic!("unexpected control frame: {other:?}"),
        }
    }
    panic!("no response for control request {method}");
}

#[tokio::test]
async fn store_serve_daemon_reload_and_cli_pull_over_real_iroh_without_cache_or_artifacts() {
    if !nix_available() {
        eprintln!("skipping store-path CLI e2e test: nix is not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let fixture = fixture(&temp);
    let (
        flake,
        source_config,
        target_config,
        target2_config,
        source_state,
        target_state,
        target2_state,
    ) = write_node_configs(temp.path(), &fixture);
    let cwd = temp.path();

    // One-shot CLI serve registers the root in shared store state without
    // requiring [cache] or [artifacts].
    let served = run_nod(
        &[
            "--json",
            "store",
            "serve",
            "--node-config",
            source_config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
            "--root",
            &fixture.root,
        ],
        cwd,
    );
    assert!(
        served.status.success(),
        "store serve failed: stdout={} stderr={}",
        String::from_utf8_lossy(&served.stdout),
        String::from_utf8_lossy(&served.stderr)
    );
    let served = stdout_json(&served);
    assert_eq!(served["ok"], true);
    assert_eq!(served["operation"], "store_serve");
    let served_roots = served["data"]["roots"].as_array().unwrap();
    assert_eq!(served_roots.len(), 1);
    assert_eq!(served_roots[0]["root"], fixture.root);
    assert_eq!(served_roots[0]["signer_node_id"], fixture.source_id);
    let closure_digest = served_roots[0]["closure_digest"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(closure_digest.len(), 64);
    assert_eq!(served_roots[0]["path_count"], 2);
    assert!(served["data"]["source_ticket"].is_string());

    // Start the source daemon over the same shared state; initialize reloads
    // published.json and verifies the closure.
    let source_socket = temp.path().join("source.sock");
    let mut source_daemon = tokio::process::Command::new(nod_bin())
        .args([
            "daemon",
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            source_config.to_str().unwrap(),
            "--state-dir",
            source_state.to_str().unwrap(),
            "--socket",
            source_socket.to_str().unwrap(),
            "--interval",
            "60",
            "--gate-interval",
            "0",
        ])
        .current_dir(cwd)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .env_remove("NOD_STATE_DIR")
        .env("NOD_DAEMON_SOCKET", cwd.join("no-daemon.sock"))
        .env("NIX_CONFIG", "build-users-group =")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = wait_daemon_ready(&source_socket, &flake, cwd).await;
    let descriptor = &status["data"]["snapshot"]["node_descriptor"];
    let source_node_id = descriptor["node_id"].as_str().unwrap();
    assert_eq!(source_node_id, fixture.source_id);
    let transports = descriptor["transports"].as_array().unwrap();
    let ticket = transports
        .iter()
        .find(|entry| entry["transport"] == "iroh" && entry["ready"] == true)
        .and_then(|entry| entry["address"].as_str())
        .unwrap_or_else(|| panic!("no ready iroh transport in descriptor: {descriptor}"))
        .to_string();
    assert!(ticket.starts_with("nod-iroh:v1:"), "ticket: {ticket}");

    let serve_response = control_request(
        &source_socket,
        "capability.execute",
        json!({
            "capability": "store.serve",
            "arguments": {
                "roots": [fixture.root],
            }
        }),
    )
    .await;
    assert!(
        serve_response.get("error").is_none(),
        "capability.execute store.serve failed: {serve_response}"
    );
    let serve_result = &serve_response["result"]["result"];
    assert_eq!(serve_result["roots"][0]["root"], fixture.root);
    assert_eq!(serve_result["roots"][0]["closure_digest"], closure_digest);
    assert_eq!(
        serve_result["roots"][0]["signer_node_id"],
        fixture.source_id
    );
    assert_eq!(serve_result["source_ticket"], ticket);

    let source = format!("{}={}", fixture.source_id, ticket);
    let pull_args = [
        "--json",
        "store",
        "pull",
        "--node-config",
        target_config.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
        "--root",
        &fixture.root,
        "--source",
        &source,
        "--idempotency-key",
        "cli-e2e-pull-1",
    ];
    let pulled = run_nod(&pull_args, cwd);
    assert!(
        pulled.status.success(),
        "store pull failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pulled.stdout),
        String::from_utf8_lossy(&pulled.stderr)
    );
    let pulled = stdout_json(&pulled);
    assert_eq!(pulled["ok"], true, "{pulled}");
    assert_eq!(pulled["operation"], "store_pull");
    let report = &pulled["data"];
    assert_eq!(report["root"], fixture.root);
    assert_eq!(report["closure_digest"], closure_digest);
    assert_eq!(report["source_node_id"], fixture.source_id);
    assert_eq!(report["paths_total"], 2);
    assert_eq!(report["paths_missing"], 2);
    assert_eq!(report["paths_imported"], 2);
    assert_eq!(report["paths_already_present"], 0);
    assert!(report["bytes_downloaded"].as_u64().unwrap() > 0);
    assert_eq!(report["idempotent_replay"], false);
    assert!(report["gc_root"].as_str().is_some());
    let serialized = serde_json::to_string(&pulled).unwrap();
    assert!(
        !serialized.contains("nod-iroh:v1:"),
        "ticket leaked: {serialized}"
    );

    // Target custom store contains the root and references.
    let info = run_nix(
        Command::new("nix")
            .arg("path-info")
            .arg("--store")
            .arg(&fixture.target_store)
            .arg("--json")
            .arg(&fixture.root),
    );
    let info: Value = serde_json::from_str(&info).unwrap();
    assert_eq!(info[0]["path"], fixture.root);

    // Idempotent replay returns the recorded report without touching the target
    // store or source again.
    let replay = run_nod(&pull_args, cwd);
    assert!(
        replay.status.success(),
        "replay failed: stdout={} stderr={}",
        String::from_utf8_lossy(&replay.stdout),
        String::from_utf8_lossy(&replay.stderr)
    );
    let replay = stdout_json(&replay);
    assert_eq!(replay["ok"], true, "{replay}");
    assert_eq!(replay["data"]["idempotent_replay"], true);
    assert_eq!(replay["data"]["closure_digest"], closure_digest);

    // Source daemon exposed store_distribution metrics and typed events.
    let metrics = run_nod(
        &[
            "--json",
            "daemon",
            "metrics",
            "--format",
            "json",
            "--socket",
            source_socket.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ],
        cwd,
    );
    assert!(
        metrics.status.success(),
        "metrics failed: {}",
        String::from_utf8_lossy(&metrics.stderr)
    );
    let metrics = stdout_json(&metrics);
    let store_metrics = &metrics["data"]["metrics"]["store_distribution"];
    assert!(
        store_metrics["served_requests"].as_u64().unwrap() >= 1,
        "store metrics: {store_metrics}"
    );
    assert!(
        store_metrics["served_bytes"].as_u64().unwrap() > 0,
        "store metrics: {store_metrics}"
    );
    assert!(
        store_metrics["publications"].as_u64().unwrap() >= 1,
        "store metrics: {store_metrics}"
    );

    let events = run_nod(
        &[
            "--json",
            "daemon",
            "events",
            "--tail",
            "100",
            "--socket",
            source_socket.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ],
        cwd,
    );
    assert!(events.status.success());
    let events = stdout_json(&events);
    let serialized_events = serde_json::to_string(&events).unwrap();
    assert!(serialized_events.contains("store_path_served"));
    assert!(
        !serialized_events.contains("nod-iroh:v1:"),
        "ticket leaked in events"
    );

    // Target state layout used a fresh private/shared tree, not ambient paths.
    assert!(target_state.join("shared/store").is_dir());
    assert!(target_state.join("shared/store/roots").is_dir());

    // Daemon capability path: a second target daemon executes `store.pull`
    // through the local capability handler over its control socket.
    let target2_socket = temp.path().join("target2.sock");
    let mut target2_daemon = tokio::process::Command::new(nod_bin())
        .args([
            "daemon",
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            target2_config.to_str().unwrap(),
            "--state-dir",
            target2_state.to_str().unwrap(),
            "--socket",
            target2_socket.to_str().unwrap(),
            "--interval",
            "60",
            "--gate-interval",
            "0",
        ])
        .current_dir(cwd)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .env_remove("NOD_STATE_DIR")
        .env("NOD_DAEMON_SOCKET", cwd.join("no-daemon.sock"))
        .env("NIX_CONFIG", "build-users-group =")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _ = wait_daemon_ready(&target2_socket, &flake, cwd).await;
    let response = control_request(
        &target2_socket,
        "capability.execute",
        json!({
            "capability": "store.pull",
            "arguments": {
                "sources": [{
                    "node_id": fixture.source_id,
                    "ticket": ticket,
                }],
                "root": fixture.root,
                "closure_digest": closure_digest,
                "idempotency_key": "daemon-capability-pull-1"
            }
        }),
    )
    .await;
    assert!(
        response.get("error").is_none(),
        "capability.execute store.pull failed: {response}"
    );
    let result = &response["result"]["result"];
    assert_eq!(result["root"], fixture.root);
    assert_eq!(result["closure_digest"], closure_digest);
    assert_eq!(result["paths_total"], 2);
    assert_eq!(result["paths_imported"], 2);
    assert_eq!(result["paths_already_present"], 0);
    assert_eq!(result["idempotent_replay"], false);
    assert!(!serde_json::to_string(&response)
        .unwrap()
        .contains("nod-iroh:v1:"));
    let target2_store = temp.path().join("target2-store");
    let info = run_nix(
        Command::new("nix")
            .arg("path-info")
            .arg("--store")
            .arg(&target2_store)
            .arg("--json")
            .arg(&fixture.root),
    );
    let info: Value = serde_json::from_str(&info).unwrap();
    assert_eq!(info[0]["path"], fixture.root);

    let target2_metrics = run_nod(
        &[
            "--json",
            "daemon",
            "metrics",
            "--format",
            "json",
            "--socket",
            target2_socket.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ],
        cwd,
    );
    assert!(target2_metrics.status.success());
    let target2_metrics = stdout_json(&target2_metrics);
    let store_metrics = &target2_metrics["data"]["metrics"]["store_distribution"];
    assert_eq!(store_metrics["pulls_completed"], 1);
    assert_eq!(store_metrics["paths_imported"], 2);
    assert!(store_metrics["bytes_downloaded"].as_u64().unwrap() > 0);

    let target2_events = run_nod(
        &[
            "--json",
            "daemon",
            "events",
            "--tail",
            "100",
            "--socket",
            target2_socket.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ],
        cwd,
    );
    assert!(target2_events.status.success());
    let target2_events = stdout_json(&target2_events);
    assert!(serde_json::to_string(&target2_events)
        .unwrap()
        .contains("store_path_pull_completed"));

    let audit = control_request(
        &target2_socket,
        "audit.list",
        json!({"host": null, "limit": 10}),
    )
    .await;
    assert!(audit.get("error").is_none(), "audit.list failed: {audit}");
    let entries = audit["result"]["entries"].as_array().unwrap();
    let detail = entries
        .iter()
        .filter_map(|entry| entry["detail"].as_str())
        .find(|detail| detail.contains("store_pull root_hash="))
        .unwrap_or_else(|| panic!("missing store_pull audit entry: {audit}"));
    assert!(detail.contains(&closure_digest));
    assert!(
        !detail.contains("nod-iroh:v1:"),
        "ticket leaked in audit: {detail}"
    );

    let _ = target2_daemon.kill().await;
    let _ = target2_daemon.wait().await;

    let _ = source_daemon.kill().await;
    let _ = source_daemon.wait().await;
}

#[tokio::test]
async fn cli_store_serve_routes_through_running_daemon_and_reloads_external_publication() {
    if !nix_available() {
        eprintln!("skipping store-path CLI e2e test: nix is not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let fixture = fixture(&temp);
    let (
        flake,
        source_config,
        target_config,
        _target2_config,
        source_state,
        target_state,
        _target2_state,
    ) = write_node_configs(temp.path(), &fixture);
    let cwd = temp.path();
    let source_socket = temp.path().join("source-routed.sock");
    let mut source_daemon = tokio::process::Command::new(nod_bin())
        .args([
            "daemon",
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            source_config.to_str().unwrap(),
            "--state-dir",
            source_state.to_str().unwrap(),
            "--socket",
            source_socket.to_str().unwrap(),
            "--interval",
            "60",
            "--gate-interval",
            "0",
        ])
        .current_dir(cwd)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .env_remove("NOD_STATE_DIR")
        .env("NOD_DAEMON_SOCKET", cwd.join("no-daemon.sock"))
        .env("NIX_CONFIG", "build-users-group =")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = wait_daemon_ready(&source_socket, &flake, cwd).await;
    let descriptor = &status["data"]["snapshot"]["node_descriptor"];
    assert_eq!(descriptor["node_id"].as_str().unwrap(), fixture.source_id);
    let daemon_ticket = descriptor["transports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["transport"] == "iroh" && entry["ready"] == true)
        .and_then(|entry| entry["address"].as_str())
        .unwrap_or_else(|| panic!("no ready iroh transport: {descriptor}"))
        .to_string();

    // An external one-shot publication in the same shared state is observed
    // by the daemon's periodic maintenance reload (no daemon capability call).
    let external = run_nod(
        &[
            "--json",
            "store",
            "serve",
            "--node-config",
            source_config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
            "--root",
            &fixture.root,
        ],
        cwd,
    );
    assert!(
        external.status.success(),
        "external one-shot store serve failed: stdout={} stderr={}",
        String::from_utf8_lossy(&external.stdout),
        String::from_utf8_lossy(&external.stderr)
    );
    tokio::time::sleep(Duration::from_millis(1600)).await;

    // CLI store serve with the daemon socket bound routes through the daemon
    // and returns the daemon's live endpoint ticket.
    let routed = run_nod_with_socket(
        &[
            "--json",
            "store",
            "serve",
            "--node-config",
            source_config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
            "--root",
            &fixture.root,
        ],
        cwd,
        &source_socket,
    );
    assert!(
        routed.status.success(),
        "routed store serve failed: stdout={} stderr={}",
        String::from_utf8_lossy(&routed.stdout),
        String::from_utf8_lossy(&routed.stderr)
    );
    let routed = stdout_json(&routed);
    assert_eq!(routed["ok"], true, "{routed}");
    assert_eq!(routed["operation"], "store_serve");
    let served = &routed["data"];
    assert_eq!(served["roots"][0]["root"], fixture.root);
    assert_eq!(served["roots"][0]["signer_node_id"], fixture.source_id);
    assert_eq!(served["source_ticket"], daemon_ticket);
    let closure_digest = served["roots"][0]["closure_digest"]
        .as_str()
        .unwrap()
        .to_string();

    let source = format!("{}={}", fixture.source_id, daemon_ticket);
    let pull_args = [
        "--json",
        "store",
        "pull",
        "--node-config",
        target_config.to_str().unwrap(),
        "--flake",
        flake.to_str().unwrap(),
        "--root",
        &fixture.root,
        "--source",
        &source,
        "--idempotency-key",
        "cli-routed-pull-1",
    ];
    let pulled = run_nod(&pull_args, cwd);
    assert!(
        pulled.status.success(),
        "store pull failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pulled.stdout),
        String::from_utf8_lossy(&pulled.stderr)
    );
    let pulled = stdout_json(&pulled);
    assert_eq!(pulled["ok"], true, "{pulled}");
    assert_eq!(pulled["data"]["closure_digest"], closure_digest);
    assert_eq!(pulled["data"]["paths_imported"], 2);
    assert!(target_state.join("shared/store/roots").is_dir());

    let metrics = run_nod(
        &[
            "--json",
            "daemon",
            "metrics",
            "--format",
            "json",
            "--socket",
            source_socket.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ],
        cwd,
    );
    assert!(metrics.status.success());
    let metrics = stdout_json(&metrics);
    assert!(
        metrics["data"]["metrics"]["store_distribution"]["served_requests"]
            .as_u64()
            .unwrap()
            >= 1
    );
    let _ = source_daemon.kill().await;
    let _ = source_daemon.wait().await;
}
