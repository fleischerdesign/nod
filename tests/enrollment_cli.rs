//! `nod coordinator enrollment` CLI contract tests using a temporary
//! coordinator node key, node config and state directory.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use nod::domain::enrollment::EnrollmentTokenV1;
use nod::domain::identity::NodeKeypair;
use serde_json::Value;

fn nod() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nod"))
}

fn parse_json(output: &std::process::Output) -> Value {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "expected one JSON line: {text}");
    serde_json::from_str(lines[0]).expect("stdout is JSON")
}

struct Setup {
    _dir: tempfile::TempDir,
    key: NodeKeypair,
    config: std::path::PathBuf,
    state: std::path::PathBuf,
    home: std::path::PathBuf,
    socket: std::path::PathBuf,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let key = NodeKeypair::from_secret_bytes([42; 32]);
    let key_path = dir.path().join("node.key");
    std::fs::write(&key_path, key.secret_bytes_for_store()).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = dir.path().join("node.toml");
    let node_id = key.node_id().to_hex();
    std::fs::write(
        &config,
        format!(
            "[identity]\nkey_path = \"{}\"\nnode_id = \"{node_id}\"\n\n[trust]\ntenant = \"acme\"\ntrust_domain = \"default\"\n\n[coordinator]\nenabled = true\nnode_id = \"{node_id}\"\naddresses = [\"https://coord.example.org\"]\n\n[coordinator.enrollment]\nenabled = true\npending_ttl_secs = 3600\n",
            key_path.display()
        ),
    )
    .unwrap();
    let state = dir.path().join("state");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let socket = dir.path().join("missing.sock");
    Setup {
        _dir: dir,
        key,
        config,
        state,
        home,
        socket,
    }
}

impl Setup {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = nod();
        command
            .current_dir(self._dir.path())
            .args(args)
            .env("HOME", &self.home)
            .env("NOD_STATE_DIR", &self.state)
            .env("NOD_DAEMON_SOCKET", &self.socket)
            .env_remove("NOD_POLICY")
            .env_remove("NOD_NODE_CONFIG");
        command
    }

    fn run_json(&self, args: &[&str]) -> Value {
        let output = self.command(args).output().expect("nod binary runs");
        assert!(
            output.status.success(),
            "args {args:?} failed: stderr={} stdout={}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        let value = parse_json(&output);
        assert_eq!(value["ok"], true, "{value}");
        value
    }
}

fn enrollment_args<'a>(setup: &'a Setup, rest: &[&'a str]) -> Vec<&'a str> {
    let config = setup.config.to_str().unwrap();
    let state = setup.state.to_str().unwrap();
    let mut args = vec!["--json", "coordinator", "enrollment"];
    args.extend_from_slice(rest);
    args.extend_from_slice(&["--node-config", config, "--state-dir", state]);
    args
}

#[test]
fn cli_issues_lists_revokes_and_writes_exclusive_token_out() {
    let setup = setup();
    let args = enrollment_args(
        &setup,
        &[
            "token",
            "issue",
            "--kind",
            "single-device",
            "--ttl-secs",
            "600",
        ],
    );
    let issued = setup.run_json(&args);
    assert_eq!(issued["operation"], "enrollment_token_issue");
    assert!(issued["data"]["token"].is_object(), "{issued}");
    assert!(issued["data"]["token_out"].is_null());
    let token: EnrollmentTokenV1 = serde_json::from_value(issued["data"]["token"].clone()).unwrap();
    token
        .verify(&setup.key.node_id(), nod::domain::time::now())
        .unwrap();

    // Registry/private directory permissions.
    let registry = setup.state.join("private").join("enrollment-registry.json");
    assert_eq!(
        std::fs::metadata(&registry).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(setup.state.join("private"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let listed = setup.run_json(&enrollment_args(&setup, &["token", "list"]));
    assert_eq!(listed["operation"], "enrollment_tokens");
    let tokens = listed["data"]["tokens"].as_array().unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0]["token_id"], token.token_id);
    assert!(tokens[0].get("signature").is_none());
    assert!(tokens[0].get("nonce").is_none());
    let list_text = serde_json::to_string(&listed).unwrap();
    assert!(!list_text.contains(&token.signature.to_hex()));
    assert!(!list_text.contains(&token.nonce.to_hex()));

    let status = setup.run_json(&enrollment_args(&setup, &["status"]));
    assert_eq!(status["data"]["enabled"], true);
    assert_eq!(status["data"]["counts"]["tokens_active"], 1);
    assert!(!serde_json::to_string(&status)
        .unwrap()
        .contains(&token.signature.to_hex()));

    // --token-out is exclusive, private, and omits data.token.
    let out_path = setup._dir.path().join("batch.token");
    let out_str = out_path.to_str().unwrap();
    let args = enrollment_args(
        &setup,
        &[
            "token",
            "issue",
            "--kind",
            "batch",
            "--max-uses",
            "2",
            "--ttl-secs",
            "600",
            "--token-out",
            out_str,
        ],
    );
    let issued_out = setup.run_json(&args);
    assert!(issued_out["data"]["token"].is_null());
    assert_eq!(issued_out["data"]["token_out"], out_str);
    let token_out: EnrollmentTokenV1 =
        serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap();
    token_out
        .verify(&setup.key.node_id(), nod::domain::time::now())
        .unwrap();
    assert_eq!(
        std::fs::metadata(&out_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Existing path and symlink are refused with exit 2 and no new token.
    let before = setup.run_json(&enrollment_args(&setup, &["status"]));
    let tokens_before = before["data"]["counts"]["tokens_total"].clone();
    {
        let bad_path = out_path.clone();
        let args = enrollment_args(
            &setup,
            &[
                "token",
                "issue",
                "--kind",
                "single-device",
                "--token-out",
                bad_path.to_str().unwrap(),
            ],
        );
        let output = setup.command(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let error = parse_json(&output);
        assert_eq!(error["error"]["code"], "invalid_input", "{error}");
    }
    let link = setup._dir.path().join("token.link");
    std::os::unix::fs::symlink(&out_path, &link).unwrap();
    let args = enrollment_args(
        &setup,
        &[
            "token",
            "issue",
            "--kind",
            "single-device",
            "--token-out",
            link.to_str().unwrap(),
        ],
    );
    let output = setup.command(&args).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let after = setup.run_json(&enrollment_args(&setup, &["status"]));
    assert_eq!(after["data"]["counts"]["tokens_total"], tokens_before);

    // Revoke is idempotent and listed state changes.
    let token_id = token.token_id.as_str();
    let revoke_args = enrollment_args(&setup, &["token", "revoke", token_id, "--reason", "test"]);
    let revoked = setup.run_json(&revoke_args);
    assert!(revoked["data"]["token"]["revoked_at"].is_string());
    let revoked2 = setup.run_json(&revoke_args);
    assert_eq!(
        revoked2["data"]["token"]["revoked_at"],
        revoked["data"]["token"]["revoked_at"]
    );

    // Invalid flag combinations and states are invalid_input (exit 2).
    for bad in [
        enrollment_args(&setup, &["token", "issue", "--kind", "batch"]),
        enrollment_args(
            &setup,
            &[
                "token",
                "issue",
                "--kind",
                "single-device",
                "--max-uses",
                "2",
            ],
        ),
        enrollment_args(&setup, &["token", "list", "--state", "bogus"]),
        enrollment_args(&setup, &["device", "list", "--state", "bogus"]),
    ] {
        let output = setup.command(&bad).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "args {bad:?}: {output:?}");
    }
    let zero_node = "0".repeat(64);
    let missing_accept = enrollment_args(&setup, &["device", "accept", zero_node.as_str()]);
    let output = setup.command(&missing_accept).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let value = parse_json(&output);
    assert_eq!(value["error"]["code"], "enrollment.not_found");
}

#[test]
fn cli_reports_disabled_when_coordinator_enrollment_is_off() {
    let setup = setup();
    let disabled_config = setup._dir.path().join("disabled.toml");
    std::fs::write(
        &disabled_config,
        format!(
            "[identity]\nkey_path = \"{}/node.key\"\nnode_id = \"{}\"\n[trust]\ntenant = \"acme\"\ntrust_domain = \"default\"\n",
            setup._dir.path().display(),
            setup.key.node_id().to_hex()
        ),
    )
    .unwrap();
    let output = setup
        .command(&[
            "--json",
            "coordinator",
            "enrollment",
            "status",
            "--node-config",
            disabled_config.to_str().unwrap(),
            "--state-dir",
            setup.state.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = parse_json(&output);
    assert_eq!(value["error"]["code"], "enrollment.disabled");
    assert_eq!(value["error"]["kind"], "unavailable");
}
