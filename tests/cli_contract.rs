//! CLI contract tests: JSON envelopes, exit codes, stream rejection, stdout
//! purity and audit output, exercised against the real binary.

use std::process::Command;

use serde_json::Value;

fn nod() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nod"))
}

fn run(args: &[&str]) -> std::process::Output {
    nod().args(args).output().expect("nod binary runs")
}

fn stdout_json(output: &std::process::Output) -> Value {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        text.ends_with('\n'),
        "machine output must end with newline: {text:?}"
    );
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "machine output must be exactly one JSON line: {text}"
    );
    serde_json::from_str(lines[0]).expect("stdout is one JSON document")
}

fn seed_audit(state_dir: &std::path::Path, entries: Vec<nod::domain::audit::AuditEntry>) {
    let store = nod::infrastructure::state::PrivateAuditStore::open(state_dir).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use nod::domain::ports::audit_store::AuditStorePort;
        for entry in entries {
            store.record(entry).await.unwrap();
        }
    });
}

#[test]
fn coordinator_status_and_nodes_read_the_snapshot_store() {
    use nod::domain::coordinator::{CoordinatorNodeRecord, CoordinatorSnapshot};
    use nod::domain::identity::NodeKeypair;
    use nod::domain::ports::coordinator::CoordinatorSnapshotStorePort;
    use nod::domain::time::from_unix_secs;

    let dir = tempfile::tempdir().unwrap();
    let coordinator = NodeKeypair::from_secret_bytes([31; 32]).node_id();
    let node = NodeKeypair::from_secret_bytes([32; 32]).node_id();
    let snapshot = CoordinatorSnapshot {
        schema_version: nod::domain::coordinator::COORDINATOR_SNAPSHOT_VERSION,
        coordinator_node_id: coordinator,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        generated_at: from_unix_secs(1_700_000_000),
        nodes: vec![CoordinatorNodeRecord {
            node_id: node,
            name: "node-a".into(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            endpoint: "ticket-a".into(),
            online: true,
            last_seen: Some(from_unix_secs(1_700_000_000)),
            last_heartbeat_sequence: 1,
            labels: Default::default(),
            tags: Vec::new(),
            roles: Vec::new(),
            capabilities: Vec::new(),
            last_desired_version: None,
            last_applied_revision: None,
            last_error: None,
        }],
        queue: Vec::new(),
        leases: Vec::new(),
        audit: Default::default(),
        cache_availability: Vec::new(),
    };
    let store = nod::infrastructure::state::FileCoordinatorSnapshotStore::new(dir.path());
    store.save(&snapshot).unwrap();

    let status = nod()
        .args([
            "--json",
            "coordinator",
            "status",
            "--state-dir",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value = stdout_json(&status);
    assert_eq!(value["operation"], "coordinator_status");
    assert_eq!(value["data"]["snapshot"]["nodes"][0]["name"], "node-a");

    let nodes = nod()
        .args([
            "--json",
            "coordinator",
            "nodes",
            "--tenant",
            "acme",
            "--online",
            "true",
            "--state-dir",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        nodes.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&nodes.stderr)
    );
    let value = stdout_json(&nodes);
    assert_eq!(value["operation"], "coordinator_nodes");
    assert_eq!(value["data"]["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(value["data"]["nodes"][0]["node_id"], node.to_hex());
}

#[test]
fn capabilities_json_is_one_valid_envelope() {
    let output = run(&["--json", "capabilities"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["ok"], true);
    assert_eq!(value["operation"], "capabilities_list");
    let operations = value["data"]["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 67);
    assert_eq!(operations[0]["id"], "capabilities_list");
    assert_eq!(operations[11]["id"], "sync_rollback");
    assert_eq!(operations[11]["effect"], "destructive");
    assert_eq!(operations[11]["scope"], "required");
    assert_eq!(operations[11]["idempotency"], "non_idempotent");
    assert_eq!(operations[11]["open_world"], true);
    assert_eq!(operations[11]["mcp_exposed"], true);
    assert_eq!(operations[29]["id"], "integration_rollback");
    assert_eq!(operations[29]["effect"], "destructive");
    assert_eq!(operations[29]["scope"], "none");
    assert_eq!(operations[29]["idempotency"], "non_idempotent");
    assert_eq!(operations[29]["open_world"], true);
    assert_eq!(operations[29]["mcp_exposed"], true);
    assert_eq!(operations[30]["id"], "integration_check");
    assert_eq!(operations[30]["effect"], "read_only");
    assert_eq!(operations[30]["open_world"], false);
    assert_eq!(operations[30]["mcp_exposed"], true);
    assert_eq!(operations[31]["id"], "audit_list");
    assert_eq!(operations[32]["id"], "approval_request");
    assert_eq!(operations[32]["effect"], "state_changing");
    assert_eq!(operations[32]["scope"], "none");
    assert_eq!(operations[32]["idempotency"], "non_idempotent");
    assert_eq!(operations[32]["open_world"], false);
    assert_eq!(operations[32]["mcp_exposed"], true);
    assert_eq!(operations[33]["id"], "store_pull");
    assert_eq!(operations[33]["effect"], "state_changing");
    assert_eq!(operations[33]["open_world"], true);
    assert_eq!(operations[33]["mcp_exposed"], true);
    assert_eq!(operations[34]["id"], "store_serve");
    assert_eq!(operations[34]["effect"], "state_changing");
    assert_eq!(operations[34]["open_world"], true);
    assert_eq!(operations[34]["mcp_exposed"], true);
    assert_eq!(operations[35]["id"], "cache_serve");
    assert_eq!(operations[35]["effect"], "state_changing");
    assert_eq!(operations[35]["open_world"], true);
    assert_eq!(operations[35]["mcp_exposed"], true);
    for (index, id) in [
        (36, "cache_status"),
        (37, "cache_push"),
        (38, "cache_verify"),
        (39, "cache_gc"),
        (40, "cache_pin"),
        (41, "cache_unpin"),
        (42, "cache_export"),
        (43, "cache_delete"),
        (44, "cache_rebuild_index"),
    ] {
        assert_eq!(operations[index]["id"], id);
        assert_eq!(operations[index]["mcp_exposed"], true);
    }
    assert_eq!(operations[0]["mcp_exposed"], false);
    assert_eq!(operations[1]["mcp_exposed"], true);
    assert_eq!(operations[1]["open_world"], true);
    assert_eq!(operations[30]["open_world"], false);
    assert_eq!(operations[8]["id"], "pull_status");
    assert_eq!(operations[8]["mcp_exposed"], true);
    assert_eq!(operations[8]["effect"], "read_only");
    let ownership = operations
        .iter()
        .find(|operation| operation["id"] == "daemon_ownership")
        .expect("daemon_ownership is in the catalog");
    assert_eq!(ownership["effect"], "read_only");
    assert_eq!(ownership["scope"], "none");
    assert_eq!(ownership["idempotency"], "pure");
    assert_eq!(ownership["open_world"], true);
    assert_eq!(ownership["mcp_exposed"], true);
}

#[test]
fn json_error_is_an_envelope_with_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&[
        "--json",
        "integration",
        "status",
        "--flake",
        dir.path().to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    let value = stdout_json(&output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "integration_status");
    assert_eq!(value["error"]["kind"], "config");
    assert_eq!(value["error"]["code"], "config");
    assert_eq!(value["error"]["retryable"], false);
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no integrations"));
}

#[test]
fn json_stream_is_rejected_for_non_streaming_operations() {
    let output = run(&["--json-stream", "capabilities"]);
    assert_eq!(output.status.code(), Some(2));
    let value = stdout_json(&output);
    assert_eq!(value["type"], "result");
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "capabilities_list");
    assert_eq!(value["error"]["code"], "invalid_input");
}

#[test]
fn conflicting_json_flags_are_invalid_input() {
    let output = run(&["--json", "--json-stream", "capabilities"]);
    assert_eq!(output.status.code(), Some(2));
    let value = stdout_json(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "capabilities_list");
    assert_eq!(value["error"]["code"], "invalid_input");
}

#[test]
fn logs_go_to_stderr_and_never_pollute_stdout() {
    let output = nod()
        .args(["--json", "--log-format", "json", "capabilities"])
        .env("RUST_LOG", "debug")
        .output()
        .unwrap();
    assert!(output.status.success());
    let value = stdout_json(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["operation"], "capabilities_list");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\"level\":\"DEBUG\"") || stderr.contains("\"level\":\"debug\""),
        "expected debug log on stderr, got: {stderr}"
    );
}

#[test]
fn audit_json_reads_the_versioned_store() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    seed_audit(
        &state_dir,
        vec![nod::domain::audit::AuditEntry::at(
            nod::domain::time::from_unix_secs(1_700_000_000),
            "atlas",
            nod::domain::audit::AuditOperation::deploy(),
            "completed",
        )
        .with_revision("abc123")
        .with_duration_ms(120)],
    );
    let missing_socket = dir.path().join("missing.sock");
    let output = nod()
        .args(["--json", "audit", "--flake", dir.path().to_str().unwrap()])
        .env("NOD_STATE_DIR", &state_dir)
        .env("NOD_DAEMON_SOCKET", &missing_socket)
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["operation"], "audit_list");
    let entries = value["data"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["host"], "atlas");
    assert_eq!(entries[0]["operation"], "deploy");
    assert_eq!(entries[0]["at"], "2023-11-14T22:13:20Z");
}

#[test]
fn iso_rejects_unsupported_format_without_invoking_nix() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let nix = bin.join("nix");
    std::fs::write(
        &nix,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$NOD_TEST_NIX_LOG\"\nexit 0\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&nix).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&nix, permissions).unwrap();

    let log = dir.path().join("nix.log");
    let state_dir = dir.path().join("state");
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = nod()
        .args([
            "--json",
            "iso",
            "--format",
            "vmdk",
            "--flake",
            flake.to_str().unwrap(),
        ])
        .env("PATH", path)
        .env("NOD_STATE_DIR", &state_dir)
        .env("NOD_DAEMON_SOCKET", dir.path().join("missing.sock"))
        .env("NOD_TEST_NIX_LOG", &log)
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "iso");
    assert_eq!(value["error"]["kind"], "config");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("unsupported iso format `vmdk`"));
    assert!(message.contains("supported: iso, raw-efi, qcow2"));
    assert!(
        !log.exists(),
        "nix must not be invoked for an unsupported format"
    );
}

#[test]
fn offline_sync_status_flag_parses() {
    let output = run(&["sync", "status", "--offline", "--help"]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("--offline"),
        "help should document --offline: {text}"
    );
}

#[test]
fn json_stream_allowed_for_streaming_operation_emits_final_result_line() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&[
        "--json-stream",
        "switch",
        "--concurrency",
        "0",
        "--flake",
        dir.path().to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    let value = stdout_json(&output);
    assert_eq!(value["type"], "result");
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "deploy_apply");
    assert_eq!(value["error"]["code"], "config");
}

#[test]
fn broken_pipe_on_machine_output_is_clean() {
    use std::process::Stdio;
    let mut child = nod()
        .args(["--json", "capabilities"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Close the read end immediately so the child hits EPIPE on a large write.
    drop(child.stdout.take());
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "broken pipe should be treated as a clean end of output, got {status:?}"
    );
}
#[test]
fn approve_and_approvals_round_trip_with_policy_flag() {
    let dir = tempfile::tempdir().unwrap();
    let actor = nod::infrastructure::identity::current_actor();
    let policy_path = dir.path().join("policy.toml");
    std::fs::write(
        &policy_path,
        format!(
            r#"version = 1
default = "allow"
approvers = ["uid:{}"]

[[rules]]
id = "deploy"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "require_approval"
require_plan = true
"#,
            actor.uid
        ),
    )
    .unwrap();
    let state_dir = dir.path().join("state");
    let missing_socket = dir.path().join("missing.sock");
    let output = nod()
        .args([
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "approve",
            "--capability",
            "deploy_apply",
            "--plan-hash",
            "sha256:abc",
            "--ttl",
            "15m",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ])
        .env("NOD_DAEMON_SOCKET", &missing_socket)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["operation"], "approve");
    assert_eq!(value["data"]["capability"], "deploy_apply");
    assert_eq!(value["data"]["plan_hash"], "sha256:abc");
    assert_eq!(value["data"]["created_by"]["uid"], actor.uid);
    let approval_id = value["data"]["id"].as_str().unwrap().to_string();

    let list = nod()
        .args([
            "--json",
            "approvals",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ])
        .env("NOD_DAEMON_SOCKET", &missing_socket)
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    let value = stdout_json(&list);
    assert_eq!(value["ok"], true);
    assert_eq!(value["operation"], "approvals");
    let approvals = value["data"]["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0]["id"], approval_id);
}

#[test]
fn policy_load_rejects_require_plan_rules_matching_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("bad-policy.toml");
    std::fs::write(
        &policy_path,
        r#"version = 1
default = "allow"

[[rules]]
id = "rollback-plan"
actors = ["*"]
capabilities = ["rollback_*", "*"]
effect = "allow"
require_plan = true
"#,
    )
    .unwrap();

    let output = nod()
        .args([
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "capabilities",
        ])
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let value = stdout_json(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["kind"], "config");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("rollback_apply"),
        "{value}"
    );
}

#[test]
fn policy_flag_and_env_enforce_cli_governance() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("deny.toml");
    std::fs::write(&policy_path, "version = 1\ndefault = \"deny\"\n").unwrap();

    let output = nod()
        .args([
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "capabilities",
        ])
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let value = stdout_json(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "capabilities_list");
    assert_eq!(value["error"]["kind"], "refused");
    assert_eq!(value["error"]["code"], "policy.denied");
    assert_eq!(value["error"]["retryable"], false);

    let env_output = nod()
        .args(["--json", "capabilities"])
        .env("NOD_POLICY", &policy_path)
        .output()
        .unwrap();
    assert_eq!(env_output.status.code(), Some(3));
    let value = stdout_json(&env_output);
    assert_eq!(value["error"]["code"], "policy.denied");
}

#[test]
fn cli_integration_rollback_uses_the_integration_rollback_capability() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.toml");
    std::fs::write(
        &policy_path,
        r#"version = 1
default = "deny"

[[rules]]
id = "allow-integration-rollback"
actors = ["*"]
capabilities = ["integration_rollback"]
effect = "allow"
"#,
    )
    .unwrap();
    let output = nod()
        .args([
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "integration",
            "rollback",
            "example",
            "--flake",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let value = stdout_json(&output);
    assert_eq!(value["operation"], "integration_rollback");
    assert_ne!(
        value["error"]["code"], "policy.denied",
        "integration_rollback must be authorized by the integration_rollback capability: {value}"
    );
}

#[test]
fn cli_only_command_is_authorized_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("deny.toml");
    std::fs::write(&policy_path, "version = 1\ndefault = \"deny\"\n").unwrap();
    let output = nod()
        .args([
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "config",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let value = stdout_json(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "config");
    assert_eq!(value["error"]["kind"], "refused");
    assert_eq!(value["error"]["code"], "policy.denied");
}

#[test]
fn audit_verify_requires_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("missing.sock");
    let output = nod()
        .args([
            "--json",
            "audit",
            "--verify",
            "--socket",
            socket.to_str().unwrap(),
        ])
        .env_remove("NOD_DAEMON_SOCKET")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let value = stdout_json(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["operation"], "audit_verify");
    assert_eq!(value["error"]["kind"], "unavailable");
    assert_eq!(value["error"]["code"], "audit.unavailable");
}

#[test]
fn audit_human_output_shows_actor_and_run_id() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    seed_audit(
        &state_dir,
        vec![nod::domain::audit::AuditEntry::at(
            nod::domain::time::from_unix_secs(1_700_000_000),
            "atlas",
            nod::domain::audit::AuditOperation::deploy(),
            "completed",
        )
        .with_revision("abc123")
        .with_duration_ms(120)
        .with_actor(Some(nod::domain::actor::Actor {
            uid: 1000,
            user: "alice".to_string(),
            groups: vec!["ops".to_string()],
            agent: None,
        }))
        .with_run_id(Some(nod::domain::event::RunId("run-123".to_string())))],
    );
    let missing_socket = dir.path().join("missing.sock");
    let output = nod()
        .args(["audit", "--flake", dir.path().to_str().unwrap()])
        .env("NOD_STATE_DIR", &state_dir)
        .env("NOD_DAEMON_SOCKET", &missing_socket)
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("alice"), "stdout: {stdout}");
    assert!(stdout.contains("run-123"), "stdout: {stdout}");
    assert!(stdout.contains("1000"), "stdout: {stdout}");
}

#[test]
fn policy_window_closed_includes_next_open_in_json_and_human_output() {
    use chrono::Datelike;
    let dir = tempfile::tempdir().unwrap();
    let today = chrono::Utc::now().weekday();
    let closed_day = if today == chrono::Weekday::Mon {
        "Tue"
    } else {
        "Mon"
    };
    let policy_path = dir.path().join("window.toml");
    std::fs::write(
        &policy_path,
        format!(
            r#"version = 1
default = "allow"

[[rules]]
id = "closed"
actors = ["*"]
capabilities = ["capabilities_list"]
effect = "allow"
windows = [{{ days = ["{closed_day}"], start = "00:00", end = "23:59", timezone = "UTC" }}]
"#
        ),
    )
    .unwrap();

    let json_output = nod()
        .args([
            "--json",
            "--policy",
            policy_path.to_str().unwrap(),
            "capabilities",
        ])
        .output()
        .unwrap();
    assert_eq!(json_output.status.code(), Some(3));
    let value = stdout_json(&json_output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "policy.window_closed");
    assert_eq!(value["error"]["retryable"], true);
    let next_open = value["error"]["details"]["next_open"]
        .as_str()
        .expect("JSON error carries next_open");
    assert!(next_open.ends_with('Z'), "next_open: {next_open}");

    let human_output = nod()
        .args(["--policy", policy_path.to_str().unwrap(), "capabilities"])
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert_eq!(human_output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&human_output.stderr);
    assert!(
        stderr.contains("next_open"),
        "human error must include next_open: {stderr}"
    );
    assert!(
        stderr.contains(next_open),
        "human error must include the next_open timestamp: {stderr}"
    );
}

#[test]
fn canary_gate_flags_are_documented_on_lifecycle_sync_and_daemon_help() {
    for command in ["switch", "test", "boot", "sync", "daemon"] {
        let output = run(&[command, "--help"]);
        assert!(
            output.status.success(),
            "{command} --help failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("--canary-hold-secs"),
            "{command} help missing --canary-hold-secs: {text}"
        );
        assert!(
            text.contains("--require-canary-healthy"),
            "{command} help missing --require-canary-healthy: {text}"
        );
    }
}

#[test]
fn cache_cli_operations_run_against_strict_node_config() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::write(
        dir.path().join("flake.nix"),
        "{ inputs = {}; outputs = { self }: { nixosConfigurations = {}; }; }\n",
    )
    .unwrap();
    let node_config = dir.path().join("node.toml");
    std::fs::write(
        &node_config,
        format!(
            "[state]\nroot = \"{}\"\n\n[cache]\nenabled = true\n\n[cache.trust]\nrequire_manifest_signature = false\nrequire_nix_signatures = false\nallow_unsigned = true\n",
            state.display()
        ),
    )
    .unwrap();
    let flake = dir.path().to_str().unwrap();
    let config = node_config.to_str().unwrap();
    let run_cache = |args: &[&str]| {
        nod()
            .env("NOD_STATE_DIR", dir.path().join("governance"))
            .args(args)
            .output()
            .expect("nod binary runs")
    };
    let status = run_cache(&[
        "--json",
        "cache",
        "status",
        "--flake",
        flake,
        "--node-config",
        config,
    ]);
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value = stdout_json(&status);
    assert_eq!(value["operation"], "cache_status");
    assert_eq!(value["data"]["namespace"], "default");
    assert_eq!(value["data"]["manifests"], 0);

    let verify = run_cache(&[
        "--json",
        "cache",
        "verify",
        "--flake",
        flake,
        "--node-config",
        config,
    ]);
    assert!(
        verify.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let value = stdout_json(&verify);
    assert_eq!(value["operation"], "cache_verify");
    assert_eq!(value["data"]["ok"], true);

    let gc = run_cache(&[
        "--json",
        "cache",
        "gc",
        "--dry-run",
        "--flake",
        flake,
        "--node-config",
        config,
    ]);
    assert!(
        gc.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&gc.stderr)
    );
    let value = stdout_json(&gc);
    assert_eq!(value["operation"], "cache_gc");
    assert_eq!(value["data"]["executed"], false);

    // HTTP listener requires an explicit listen address.
    let bad_config = dir.path().join("bad-node.toml");
    std::fs::write(
        &bad_config,
        format!(
            "[state]\nroot = \"{}\"\n\n[cache]\nenabled = true\n\n[cache.http]\nenabled = true\n",
            state.display()
        ),
    )
    .unwrap();
    let bad = run_cache(&[
        "--json",
        "cache",
        "status",
        "--flake",
        flake,
        "--node-config",
        bad_config.to_str().unwrap(),
    ]);
    assert_eq!(bad.status.code(), Some(2));
    let value = stdout_json(&bad);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["kind"], "config");
}

#[test]
fn pull_status_json_and_human_output_read_the_target_queue() {
    use nod::domain::identity::{NodeKeypair, Nonce, Signature};
    use nod::domain::node_config::GitOpsPullAction;
    use nod::domain::permit::{GitOpsPermit, PullPermitState, StoreClosureSource};
    use nod::domain::ports::pull_permit::PullPermitStatePort;
    use nod::infrastructure::state::PrivatePullPermitStore;

    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    std::fs::write(
        dir.path().join("flake.nix"),
        "{ inputs = {}; outputs = { self }: { nixosConfigurations = {}; }; }\n",
    )
    .unwrap();
    let node_config = dir.path().join("node.toml");
    std::fs::write(
        &node_config,
        format!(
            "[state]\nroot = \"{}\"\n\n[identity]\nkey_path = \"/tmp/nod-cli-test-node.key\"\n\n[transport.iroh]\nenabled = true\n\n[capabilities]\nenabled = [\"desired.gitops\", \"store.pull\", \"exec.activate\", \"exec.health\", \"exec.status\"]\n\n[authority]\nkind = \"local_gitops\"\n\n[gitops.pull]\nenabled = true\nactions = [\"switch\"]\n",
            state_dir.display()
        ),
    )
    .unwrap();
    let authority = NodeKeypair::from_secret_bytes([44; 32]);
    let stamp = nod::domain::time::now();
    let mut permit = GitOpsPermit {
        permit_id: "permit-cli-1".into(),
        plan_hash: format!("sha256:{}", "a".repeat(64)),
        revision: "abc".into(),
        target_host: "host-a".into(),
        action: GitOpsPullAction::Switch,
        expected_closure: format!("/nix/store/{}", "0".repeat(32) + "-host-a"),
        expected_closure_digest: "b".repeat(64),
        store_sources: vec![StoreClosureSource {
            node_id: authority.node_id(),
            source_ticket: "nod-iroh:v1:ticket".into(),
        }],
        release_authorization: None,
        authority_epoch: 1,
        sequence: 1,
        tenant: None,
        trust_domain: None,
        issued_at: stamp,
        expires_at: stamp + chrono::Duration::seconds(300),
        nonce: Nonce::from_bytes([8; 32]),
        signer: authority.node_id(),
        signature: Signature::from_bytes([0; 64]),
    };
    permit.sign(&authority).unwrap();
    let mut state = PullPermitState::new("host-a");
    state.check_acceptance(&permit).unwrap();
    state.accept(permit, stamp);
    let store = PrivatePullPermitStore::new(&state_dir);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        store.save(&state).await.unwrap();
    });

    let json = nod()
        .args([
            "--json",
            "sync",
            "--flake",
            dir.path().to_str().unwrap(),
            "--node-config",
            node_config.to_str().unwrap(),
            "pull-status",
        ])
        .env("NOD_STATE_DIR", &state_dir)
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert!(
        json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json.stderr)
    );
    let value = stdout_json(&json);
    assert_eq!(value["operation"], "pull_status");
    assert_eq!(value["data"]["enabled"], true);
    assert_eq!(value["data"]["target_host"], "host-a");
    assert_eq!(value["data"]["last_sequence"], 1);
    assert_eq!(value["data"]["pending"][0]["permit_id"], "permit-cli-1");

    let human = nod()
        .args([
            "sync",
            "--flake",
            dir.path().to_str().unwrap(),
            "--node-config",
            node_config.to_str().unwrap(),
            "pull-status",
        ])
        .env("NOD_STATE_DIR", &state_dir)
        .env_remove("NOD_POLICY")
        .output()
        .unwrap();
    assert!(
        human.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("pull executor enabled"), "{text}");
    assert!(text.contains("host-a"), "{text}");
    assert!(text.contains("permit-cli-1"), "{text}");
    assert!(text.contains("seq=1"), "{text}");
}
