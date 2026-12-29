//! CLI `--json-stream` tests for long-running operations (P4).
//!
//! These run the real `nod` binary with fake `nix`/`nvd` tools on PATH
//! so the NDJSON event lines and final result envelope are exercised through
//! the same evaluator/deployer/provider adapters as production.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use tempfile::tempdir;

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn local_host() -> String {
    hostname::get()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|_| "localhost".to_string())
}

fn host_nod() -> Value {
    json!({
        "enable": true,
        "peerEndpoint": "127.0.0.1",
        "roles": ["server"],
        "tags": [],
        "build": {},
        "rollout": {},
        "healthChecks": {"systemd": {}},
        "hooks": {},
        "daemon": {"enable": false}
    })
}

fn fleet_json() -> String {
    let name = local_host();
    json!({
        name.clone(): {
            "peerEndpoint": "127.0.0.1",
            "roles": ["server"],
            "tags": [],
            "closureAttr": format!("#nixosConfigurations.{name}.config.system.build.toplevel"),
            "nod": host_nod()
        }
    })
    .to_string()
}

fn fake_tools(dir: &Path) -> String {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fleet = fleet_json().replace('\'', "'\\''");
    write_script(
        &bin.join("nix"),
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  eval)\n    case \"$*\" in\n      *'#nodTargets'*) echo '{{}}' ;;\n      *'builtins.attrNames'*) echo '[]' ;;\n      *) printf '%s' '{}' ;;\n    esac\n    ;;\n  build) echo '[{{\"drvPath\":\"/nix/store/fake-new.drv\",\"outputs\":{{\"out\":\"/nix/store/fake-new\"}}}}]' ;;\n  store) echo 'fake closure diff' ;;\n  *) exit 0 ;;\nesac\n",
            fleet
        ),
    );
    write_script(
        &bin.join("nvd"),
        "#!/bin/sh\nprintf '%s\\n' '- old' '+ new'\n",
    );
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn run_nod(path: &str, args: &[&str]) -> Output {
    run_nod_with_env(path, args, &[])
}

fn run_nod_with_env(path: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nod"));
    command.args(args).env("PATH", path);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn parse_lines(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each stream line is JSON"))
        .collect()
}

fn assert_operation_stream<'a>(lines: &'a [Value], operation: &str) -> &'a Value {
    let (result, events) = lines.split_last().expect("stream has a result line");
    assert_eq!(result["type"], "result");
    assert_eq!(result["ok"], true, "result: {result}");
    assert_eq!(result["operation"], operation);
    assert!(!events.is_empty(), "expected event lines before the result");
    let kinds: Vec<&str> = events
        .iter()
        .map(|line| {
            assert_eq!(line["type"], "event", "line: {line}");
            let event = &line["record"]["event"];
            assert_eq!(event["data"]["operation"], operation, "event: {event}");
            event["type"].as_str().unwrap()
        })
        .collect();
    assert_eq!(
        kinds.first().copied(),
        Some("operation_started"),
        "{kinds:?}"
    );
    assert!(kinds.contains(&"operation_progress"), "{kinds:?}");
    assert_eq!(
        kinds.last().copied(),
        Some("operation_finished"),
        "{kinds:?}"
    );
    let started = &events[0]["record"]["event"]["data"];
    assert!(started["run_id"].as_str().is_some());
    let finished = &events[events.len() - 1]["record"]["event"]["data"];
    assert_eq!(finished["ok"], true);
    assert_eq!(finished["run_id"], started["run_id"]);
    result
}

#[test]
fn cli_plan_streams_operation_events_and_result() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let path = fake_tools(dir.path());
    let output = run_nod(
        &path,
        &[
            "--json-stream",
            "plan",
            "local",
            "--flake",
            flake.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_lines(&output);
    let result = assert_operation_stream(&lines, "fleet_plan");
    assert_eq!(result["data"]["hosts"][0]["host"], local_host());
    let progress_steps: Vec<&str> = lines
        .iter()
        .filter_map(|line| {
            let event = &line["record"]["event"];
            (event["type"] == "operation_progress").then(|| event["data"]["step"].as_str().unwrap())
        })
        .collect();
    assert!(progress_steps.contains(&"build"), "{progress_steps:?}");
    assert!(progress_steps.contains(&"plan"), "{progress_steps:?}");
}

#[test]
fn cli_diff_streams_operation_events_and_result() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let path = fake_tools(dir.path());
    let output = run_nod(
        &path,
        &[
            "--json-stream",
            "diff",
            "local",
            "--flake",
            flake.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_lines(&output);
    let result = assert_operation_stream(&lines, "fleet_diff");
    let host = &result["data"]["hosts"][0];
    let status = host["status"].as_str().unwrap();
    assert!(
        status == "changed" || status == "no_active_closure",
        "unexpected diff status: {host}"
    );
    if status == "changed" {
        assert_eq!(host["diff"], "- old\n+ new");
    }
}

#[test]
fn cli_drift_streams_operation_events_and_result() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let path = fake_tools(dir.path());
    let output = run_nod(
        &path,
        &[
            "--json-stream",
            "drift",
            "local",
            "--flake",
            flake.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = parse_lines(&output);
    let result = assert_operation_stream(&lines, "fleet_drift");
    assert_eq!(result["data"]["rows"][0]["host"], local_host());
    assert_eq!(result["data"]["rows"][0]["drifted"], true);
}

fn fake_provider(dir: &Path) -> PathBuf {
    let script = dir.join("fake-provider.sh");
    write_script(
        &script,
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
    *'"op":"apply"'*)
      echo '{"applied":[],"conditions":[]}'
      ;;
  esac
done
"#,
    );
    script
}

fn provider_args<'a>(
    command: &'a str,
    desired: &'a str,
    state_dir: &'a str,
    flake: &'a str,
    apply: bool,
) -> Vec<&'a str> {
    let args = vec![
        "--json-stream",
        "integration",
        if apply { "apply" } else { "plan" },
        "--command",
        command,
        "--desired",
        desired,
        "--state-dir",
        state_dir,
        "--flake",
        flake,
    ];
    args
}

#[test]
fn cli_integration_plan_and_apply_stream_operation_events() {
    let dir = tempdir().unwrap();
    let flake = dir.path().join("flake");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&flake).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let provider = fake_provider(dir.path());
    let desired = dir.path().join("desired.json");
    std::fs::write(
        &desired,
        json!({"resources":[{"kind":"dns.record","id":"a","attributes":{}}]}).to_string(),
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        dir.path().join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let provider_str = provider.to_str().unwrap();
    let desired_str = desired.to_str().unwrap();
    let state_str = state.to_str().unwrap();
    let flake_str = flake.to_str().unwrap();
    let missing_socket = dir.path().join("missing.sock");
    let missing_socket_str = missing_socket.to_str().unwrap();
    let plan = run_nod_with_env(
        &path,
        &provider_args(provider_str, desired_str, state_str, flake_str, false),
        &[
            ("NOD_STATE_DIR", state_str),
            ("NOD_DAEMON_SOCKET", missing_socket_str),
        ],
    );
    assert!(
        plan.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let lines = parse_lines(&plan);
    let result = assert_operation_stream(&lines, "integration_plan");
    assert_eq!(result["data"]["integration"], "fake");
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|line| {
            let event = &line["record"]["event"];
            (event["type"] == "operation_progress").then(|| event["data"]["step"].as_str().unwrap())
        })
        .collect();
    assert!(steps.contains(&"observe"), "{steps:?}");
    assert!(steps.contains(&"plan"), "{steps:?}");
    assert!(steps.contains(&"verify"), "{steps:?}");

    let apply = run_nod_with_env(
        &path,
        &provider_args(provider_str, desired_str, state_str, flake_str, true),
        &[
            ("NOD_STATE_DIR", state_str),
            ("NOD_DAEMON_SOCKET", missing_socket_str),
        ],
    );
    assert!(
        apply.status.success(),
        "status: {:?} stdout: {} stderr: {}",
        apply.status.code(),
        String::from_utf8_lossy(&apply.stdout),
        String::from_utf8_lossy(&apply.stderr)
    );
    let lines = parse_lines(&apply);
    let result = assert_operation_stream(&lines, "integration_apply");
    assert_eq!(result["data"]["integration"], "fake");
    assert_eq!(result["data"]["applied"], 0);
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|line| {
            let event = &line["record"]["event"];
            (event["type"] == "operation_progress").then(|| event["data"]["step"].as_str().unwrap())
        })
        .collect();
    assert!(steps.contains(&"apply"), "{steps:?}");
}
