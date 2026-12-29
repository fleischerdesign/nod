//! Contract tests for the integration CLI surface (ADR-088): offline checks,
//! configuration validation and per-declaration state identity.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

fn nod(dir: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nod"));
    command
        .current_dir(dir)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .env_remove("NOD_AGENT_TOKEN")
        .env("NOD_DAEMON_SOCKET", dir.join("missing.sock"));
    command
}

fn parse_json(output: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or_else(|| {
            panic!(
                "no JSON output: stdout={stdout:?} stderr={:?}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    serde_json::from_str(line).expect("valid JSON envelope")
}

fn write_provider(dir: &Path, body: &str) -> PathBuf {
    let script = dir.join("fake-provider.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    script
}

fn example_provider(dir: &Path) -> PathBuf {
    let source_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("providers/example");
    let script = dir.join("nod-provider-example.py");
    std::fs::copy(source_dir.join("nod-provider-example.py"), &script).unwrap();
    let command = dir.join("nod-provider-example");
    std::fs::write(
        &command,
        format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", script.display()),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&command).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&command, permissions).unwrap();
    std::fs::copy(source_dir.join("provider.json"), dir.join("provider.json")).unwrap();
    command
}

#[test]
fn integration_check_validates_offline_settings_desired_and_env() {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path();
    let observed_marker = dir.join("observed");
    let provider = write_provider(
        dir,
        &format!(
            r#"while IFS= read -r line; do
  case "$line" in
    *'"protocol"'*)
      echo '{{"provider":"fake","version":"0.1.0","protocol":2,"kinds":[{{"id":"dns.record","description":"A record","attributes_schema":{{"type":"object","required":["content"],"properties":{{"content":{{"type":"string"}}}}}}}}],"ownership":"marker","settings_schema":{{"type":"object","required":["zone"]}}}}'
      ;;
    *'"op":"observe"'*)
      touch '{}'
      echo '{{"resources":[],"conditions":[]}}'
      ;;
  esac
done
"#,
            observed_marker.display()
        ),
    );
    std::fs::write(
        dir.join("desired.json"),
        json!({"resources":[{"kind":"dns.record","id":"a","attributes":{"content":"192.0.2.1"}}]})
            .to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("secrets.env"), "NOD_IT_SECRET=top-secret-value\n").unwrap();
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[integrations.demo]
command = "{}"
desired = "desired.json"
env = ["NOD_IT_SECRET"]
env_files = ["secrets.env"]

[integrations.demo.settings]
zone = "example.com"
"#,
            provider.display()
        ),
    )
    .unwrap();

    let output = nod(dir)
        .args([
            "--json",
            "integration",
            "check",
            "demo",
            "--config",
            config.to_str().unwrap(),
            "--flake",
            dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output);
    assert_eq!(envelope["operation"], "integration_check");
    assert_eq!(envelope["data"]["integrations"][0]["integration"], "demo");
    assert_eq!(envelope["data"]["integrations"][0]["provider"], "fake");
    assert_eq!(
        envelope["data"]["integrations"][0]["kinds"][0],
        "dns.record"
    );
    assert!(!observed_marker.exists(), "check must not observe");

    // Invalid desired attributes fail with a path before any observe.
    std::fs::write(
        dir.join("desired.json"),
        json!({"resources":[{"kind":"dns.record","id":"a","attributes":{"content":7}}]})
            .to_string(),
    )
    .unwrap();
    let output = nod(dir)
        .args([
            "--json",
            "integration",
            "check",
            "demo",
            "--config",
            config.to_str().unwrap(),
            "--flake",
            dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let envelope = parse_json(&output);
    assert_eq!(envelope["error"]["kind"], "config");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("desired.resources[0] (dns.record/a).attributes/content"),
        "{envelope}"
    );
    assert!(!observed_marker.exists());

    // Missing declared env fails before the provider starts, naming only the
    // variable and never the secret value.
    std::fs::write(
        dir.join("desired.json"),
        json!({"resources":[{"kind":"dns.record","id":"a","attributes":{"content":"192.0.2.1"}}]})
            .to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("secrets.env"), "NOD_OTHER=top-secret-value\n").unwrap();
    let output = nod(dir)
        .args([
            "--json",
            "integration",
            "check",
            "demo",
            "--config",
            config.to_str().unwrap(),
            "--flake",
            dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let envelope = parse_json(&output);
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("NOD_IT_SECRET"), "{message}");
    assert!(!message.contains("top-secret-value"), "{message}");
    assert!(!observed_marker.exists());
}

#[test]
fn two_integrations_with_the_same_adapter_keep_independent_state_and_rollback() {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path();
    let provider = example_provider(dir);
    let state_dir = dir.join("state");
    std::fs::write(
        dir.join("alpha.json"),
        json!({"resources":[{"kind":"example.record","id":"alpha-item","attributes":{"value":"a"}}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("beta.json"),
        json!({"resources":[{"kind":"example.record","id":"beta-item","attributes":{"value":"b"}}]}).to_string(),
    )
    .unwrap();
    let alpha_state = dir.join("alpha-provider.json");
    let beta_state = dir.join("beta-provider.json");
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[integrations.alpha]
command = "{}"
desired = "alpha.json"
apply = true

[integrations.alpha.settings]
state = "{}"

[integrations.beta]
command = "{}"
desired = "beta.json"
apply = true

[integrations.beta.settings]
state = "{}"
"#,
            provider.display(),
            alpha_state.display(),
            provider.display(),
            beta_state.display()
        ),
    )
    .unwrap();

    for name in ["alpha", "beta"] {
        let output = nod(dir)
            .args([
                "--json",
                "integration",
                "apply",
                name,
                "--config",
                config.to_str().unwrap(),
                "--flake",
                dir.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name} apply failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let envelope = parse_json(&output);
        assert_eq!(envelope["operation"], "integration_apply");
        assert_eq!(envelope["data"]["integration"], name);
        assert_eq!(envelope["data"]["applied"], 1);
        assert!(envelope["data"]["revision"]
            .as_str()
            .is_some_and(|revision| revision.starts_with("local:")));
    }

    for name in ["alpha", "beta"] {
        let ownership: Value = serde_json::from_str(
            &std::fs::read_to_string(
                state_dir
                    .join("shared/integrations")
                    .join(format!("{name}.ownership.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(ownership["integration"], name);
        assert!(ownership["created"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == format!("{name}-item")));
        let plan: Value = serde_json::from_str(
            &std::fs::read_to_string(
                state_dir
                    .join("shared/integrations")
                    .join(format!("{name}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(plan["integration"], name, "plan keyed by declaration name");
        assert!(
            plan["revision"]
                .as_str()
                .is_some_and(|revision| revision.starts_with("local:")),
            "rollback plan binds the declaration snapshot revision: {plan}"
        );
    }
    assert!(
        !state_dir.join("shared/integrations/example.json").exists(),
        "the adapter's handshake name never names state files"
    );
    assert!(!state_dir
        .join("shared/integrations/example.ownership.json")
        .exists());

    // Roll back alpha: its plan is loaded by declaration name and its world is
    // independent from beta's.
    let output = nod(dir)
        .args([
            "--json",
            "integration",
            "rollback",
            "alpha",
            "--config",
            config.to_str().unwrap(),
            "--flake",
            dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "alpha rollback failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output);
    assert_eq!(envelope["operation"], "integration_rollback");
    assert_eq!(envelope["data"]["integration"], "alpha");
    assert_eq!(envelope["data"]["restored"], 1);
    assert!(!state_dir.join("shared/integrations/alpha.json").exists());
    let beta_world: Value =
        serde_json::from_str(&std::fs::read_to_string(&beta_state).unwrap()).unwrap();
    assert!(beta_world.get("beta-item").is_some(), "beta was untouched");
    let alpha_world: Value =
        serde_json::from_str(&std::fs::read_to_string(&alpha_state).unwrap()).unwrap();
    assert!(
        alpha_world.get("alpha-item").is_none(),
        "alpha rollback removed only alpha"
    );
}

#[test]
fn example_provider_manifest_matches_its_protocol_v2_handshake() {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path();
    let _provider = example_provider(dir);
    let settings = dir.join("settings.json");
    std::fs::write(
        &settings,
        json!({"state": dir.join("state.json").to_str().unwrap()}).to_string(),
    )
    .unwrap();
    let provider = dir.join("nod-provider-example");
    let output = nod(dir)
        .args([
            "provider",
            "test",
            provider.to_str().unwrap(),
            "--settings",
            settings.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("manifest    ok"), "{stdout}");
    assert!(stdout.contains("PASS"), "{stdout}");
}
