//! CLI contract tests for `nod config check` / `nod config explain` (CFG-2).
//!
//! These tests use a fake `nix` executable on PATH so they run without a Nix
//! installation; real-Nix fixture coverage lives in the infrastructure
//! integration tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn nod() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nod"))
}

fn stdout_json(output: &Output) -> Value {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "expected one JSON line: {text}");
    serde_json::from_str(lines[0]).expect("stdout is one JSON envelope")
}

fn seed_repo(dir: &Path, enabled: bool) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("flake.nix"), "{ outputs = { self }: {}; }\n").unwrap();
    if enabled {
        std::fs::write(repo.join(".nod.toml"), "[config_layer]\nenabled = true\n").unwrap();
    }
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(status.success());
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["add", "."])
        .status()
        .unwrap();
    assert!(status.success());
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "init",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    repo
}

fn write_script(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("nix");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
}

fn fake_nix_dir(dir: &Path) -> PathBuf {
    dir.join("fake-bin")
}

fn run_with_env(dir: &Path, script_dir: &Path, args: &[&str], policy: Option<&Path>) -> Output {
    let home = dir.join("home");
    let state = dir.join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let path = format!(
        "{}:{}",
        script_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut command = nod();
    command
        .args(args)
        .env("PATH", path)
        .env("HOME", &home)
        .env("NOD_STATE_DIR", &state)
        .env("NOD_DAEMON_SOCKET", dir.join("missing.sock"))
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG");
    if let Some(policy) = policy {
        command.env("NOD_POLICY", policy);
    }
    command.output().unwrap()
}

fn fake_explain_script(dir: &Path) -> String {
    let log = dir.join("nix.log");
    format!(
        r#"printf '%s\n' "$*" >> "{log}"
if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "flake" ] && [ "$2" = "metadata" ]; then
  printf '{{}}\n'
elif [ "$1" = "flake" ] && [ "$2" = "show" ]; then
  printf '%s\n' '{{"nixosConfigurations":{{"alpha":{{"type":"nixos-configuration"}}}}}}'
elif [ "$1" = "eval" ]; then
  case "$*" in
    *services*foo*enable*)
      cat <<'JSON'
{{"present":true,"descriptor":{{"typeName":"bool","structured":true,"readOnly":false,"description":"Foo enabled","valuePathsAllowed":false}},"value":{{"kind":"json","json":"true","reason":null}},"defined":true,"valueExists":true,"definitions":[{{"file":"hand.nix","priority":100,"value":{{"kind":"json","json":"true","reason":null}}}}],"originAvailable":true,"effectivePriority":null}}
JSON
      ;;
    *)
      cat <<'JSON'
{{"present":false,"descriptor":null,"value":{{"kind":"unavailable","json":"","reason":"option_not_declared"}},"defined":false,"valueExists":false,"definitions":[],"originAvailable":false,"effectivePriority":null}}
JSON
      ;;
  esac
else
  echo "unexpected fake nix call: $*" >&2
  exit 2
fi"#,
        log = log.display()
    )
}

#[test]
fn config_commands_are_off_by_default_and_do_not_spawn_nix() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seed_repo(dir.path(), false);
    let fake = fake_nix_dir(dir.path());
    write_script(&fake, &fake_explain_script(dir.path()));
    let proposal = dir.path().join("changes.json");
    std::fs::write(&proposal, r#"{"changes":[],"reason":"probe"}"#).unwrap();
    let proposal_path = proposal.to_str().unwrap();
    let flake = repo.to_str().unwrap();
    for args in [
        vec!["--json", "config", "check", "--flake", flake],
        vec![
            "--json",
            "config",
            "explain",
            "services.foo.enable",
            "--flake",
            flake,
        ],
        vec![
            "--json",
            "config",
            "set",
            "services.foo.enable",
            "true",
            "--on",
            "alpha",
            "--reason",
            "probe",
            "--flake",
            flake,
        ],
        vec![
            "--json",
            "config",
            "add",
            "services.foo.package",
            "--str",
            "x",
            "--on",
            "alpha",
            "--reason",
            "probe",
            "--flake",
            flake,
        ],
        vec![
            "--json",
            "config",
            "override",
            "services.foo.enable",
            "false",
            "--on",
            "alpha",
            "--reason",
            "probe",
            "--flake",
            flake,
        ],
        vec![
            "--json",
            "config",
            "retract",
            "set-services-foo-enable-0123abcd",
            "--reason",
            "probe",
            "--flake",
            flake,
        ],
        vec![
            "--json",
            "config",
            "propose",
            "--file",
            proposal_path,
            "--flake",
            flake,
        ],
        vec!["--json", "config", "init", "--flake", flake],
        vec!["--json", "config", "init", "--verify", "--flake", flake],
        vec!["--json", "config", "commit", "--flake", flake],
        vec![
            "--json", "config", "undo", "--reason", "probe", "--flake", flake,
        ],
        vec!["--json", "config", "export", "--flake", flake],
        vec![
            "--json", "config", "export", "--system", "alpha", "--flake", flake,
        ],
        vec![
            "--json", "config", "freeze", "--reason", "probe", "--flake", flake,
        ],
    ] {
        let output = run_with_env(dir.path(), &fake, &args, None);
        assert_eq!(output.status.code(), Some(2), "args: {args:?}");
        let value = stdout_json(&output);
        assert_eq!(value["ok"], Value::Bool(false));
        assert_eq!(value["error"]["code"], "config.feature_disabled");
        assert_eq!(value["error"]["kind"], "config");
    }
    assert!(
        !dir.path().join("nix.log").exists(),
        "disabled feature must not spawn nix"
    );
    // Bare `nod config` is preserved.
    let output = run_with_env(
        dir.path(),
        &fake,
        &["--json", "config", "--flake", repo.to_str().unwrap()],
        None,
    );
    assert!(output.status.success());
    let value = stdout_json(&output);
    assert_eq!(value["operation"], "config");
    // `nod capabilities` still reports the default 69 operations.
    let output = run_with_env(dir.path(), &fake, &["--json", "capabilities"], None);
    assert!(output.status.success());
    assert_eq!(
        stdout_json(&output)["data"]["operations"]
            .as_array()
            .unwrap()
            .len(),
        69
    );
}

#[test]
fn config_explain_fake_nix_envelope_human_and_policy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seed_repo(dir.path(), true);
    let fake = fake_nix_dir(dir.path());
    write_script(&fake, &fake_explain_script(dir.path()));
    let log = dir.path().join("nix.log");
    let flake = repo.to_str().unwrap();

    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "explain",
            "services.foo.enable",
            "--flake",
            flake,
        ],
        None,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["operation"], "config_explain");
    assert_eq!(value["ok"], Value::Bool(true));
    let report = &value["data"]["report"];
    assert_eq!(report["path"]["kind"], "option");
    assert_eq!(report["path"]["option"][0], "services");
    assert_eq!(report["descriptor"]["type_name"], "bool");
    assert_eq!(report["systems"][0]["state"]["kind"], "effective_sole");
    assert_eq!(
        report["systems"][0]["observation"]["value"]["value"],
        serde_json::json!(true)
    );
    assert_eq!(report["reach"]["defined_on"][0], "alpha");

    let output = run_with_env(
        dir.path(),
        &fake,
        &["config", "explain", "services.foo.enable", "--flake", flake],
        None,
    );
    assert!(output.status.success());
    let human = String::from_utf8_lossy(&output.stdout);
    assert!(human.contains("path: services.foo.enable"));
    assert!(human.contains("state=effective_sole"));
    assert!(human.contains("Foo enabled"));

    // Unknown option yields config.option_not_found (exit 2).
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "explain",
            "missing.option",
            "--flake",
            flake,
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stdout_json(&output)["error"]["code"],
        "config.option_not_found"
    );
    assert!(stdout_json(&output)["error"]["details"].is_object());

    // Malformed dotted path is rejected as config.invalid_path (exit 2).
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "explain",
            "services..foo",
            "--flake",
            flake,
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout_json(&output)["error"]["code"], "config.invalid_path");

    // `--json-stream` is rejected because the operations are not streaming.
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json-stream",
            "config",
            "explain",
            "services.foo.enable",
            "--flake",
            flake,
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout_json(&output)["error"]["code"], "invalid_input");

    // Unsupported surface is refused (exit 3) before evaluation.
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "explain",
            "services.foo.enable",
            "--flake",
            flake,
            "--surface",
            "home-manager",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        stdout_json(&output)["error"]["code"],
        "config.unsupported_surface"
    );

    // Policy deny, host-scoped allow not matching empty hosts, and
    // require_approval fail closed before evaluation.
    let policy_dir = dir.path().join("policies");
    std::fs::create_dir_all(&policy_dir).unwrap();
    for (name, body, expected_code) in [
        (
            "deny.toml",
            "version = 1\ndefault = \"deny\"\n",
            "policy.denied",
        ),
        (
            "host-only.toml",
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"host\"\nactors = [\"*\"]\ncapabilities = [\"config_explain\"]\nscope = { hosts = [\"web-*\"] }\neffect = \"allow\"\n",
            "policy.denied",
        ),
        (
            "approval.toml",
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_explain\"]\neffect = \"require_approval\"\n",
            "policy.approval_required",
        ),
    ] {
        let policy_path = policy_dir.join(name);
        std::fs::write(&policy_path, body).unwrap();
        let calls_before = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        let output = run_with_env(
            dir.path(),
            &fake,
            &[
                "--json",
                "config",
                "explain",
                "services.foo.enable",
                "--flake",
                flake,
            ],
            Some(&policy_path),
        );
        assert_eq!(output.status.code(), Some(3), "policy {name}");
        assert_eq!(stdout_json(&output)["error"]["code"], expected_code);
        let calls_after = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        assert_eq!(calls_before, calls_after, "policy {name} must not spawn nix");
    }

    let allow_policy = policy_dir.join("allow.toml");
    std::fs::write(
        &allow_policy,
        "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"allow\"\nactors = [\"*\"]\ncapabilities = [\"config_explain\"]\neffect = \"allow\"\n",
    )
    .unwrap();
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "explain",
            "services.foo.enable",
            "--flake",
            flake,
        ],
        Some(&allow_policy),
    );
    assert!(output.status.success());
    assert_eq!(stdout_json(&output)["operation"], "config_explain");
}

fn store_path_that_exists() -> Option<PathBuf> {
    std::fs::read_dir("/nix/store")
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
}

fn fake_check_script(dir: &Path, base_store_path: &Path) -> String {
    let log = dir.join("nix.log");
    let base = base_store_path.display();
    format!(
        r#"printf '%s\n' "$*" >> "{log}"
if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "flake" ] && [ "$2" = "metadata" ]; then
  case "$*" in
    *"?rev="*)
      printf '%s\n' '{{"path":"{base}","locked":{{"rev":"deadbeef","narHash":"sha256-test"}},"revision":"deadbeef"}}'
      ;;
    *)
      printf '{{}}\n'
      ;;
  esac
elif [ "$1" = "flake" ] && [ "$2" = "show" ]; then
  printf '%s\n' '{{"nixosConfigurations":{{"alpha":{{"type":"nixos-configuration"}}}}}}'
elif [ "$1" = "eval" ]; then
  case "$*" in
    *intents*applied*)
      printf '%s\n' '{{"present":false,"valid":true,"ids":[]}}'
      ;;
    *"{base}"*)
      printf '%s\n' '{{"present":true,"descriptor":{{"typeName":"bool","structured":true,"readOnly":false,"description":null,"valuePathsAllowed":false}},"value":{{"kind":"json","json":"true","reason":null}},"defined":true,"valueExists":true,"definitions":[{{"file":"hand.nix","priority":100,"value":{{"kind":"json","json":"true","reason":null}}}}],"originAvailable":true,"effectivePriority":null}}'
      ;;
    *)
      printf '%s\n' '{{"present":true,"descriptor":{{"typeName":"bool","structured":true,"readOnly":false,"description":null,"valuePathsAllowed":false}},"value":{{"kind":"unavailable","json":"","reason":"conflicting_definitions"}},"defined":true,"valueExists":false,"definitions":[{{"file":"hand.nix","priority":100,"value":{{"kind":"json","json":"true","reason":null}}}},{{"file":"hand2.nix","priority":100,"value":{{"kind":"json","json":"true","reason":null}}}}],"originAvailable":true,"effectivePriority":null}}'
      ;;
  esac
else
  echo "unexpected fake nix call: $*" >&2
  exit 2
fi"#,
        log = log.display(),
        base = base
    )
}

#[test]
fn config_check_no_changes_and_conflict_exit_codes_without_nix() {
    // Clean tree: no_changes, exit 0, no config evaluation (`eval`/`flake show`).
    let dir = tempfile::tempdir().unwrap();
    let repo = seed_repo(dir.path(), true);
    let fake = fake_nix_dir(dir.path());
    let base_store = store_path_that_exists().expect("/nix/store available");
    write_script(&fake, &fake_check_script(dir.path(), &base_store));
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "check",
            "--flake",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["operation"], "config_check");
    assert_eq!(value["data"]["report"]["status"], "no_changes");
    assert!(value["data"]["report"]["systems"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        value["data"]["report"]["proof"]["schema_syntax"]["reason"]["code"],
        "base_equal"
    );
    let log = std::fs::read_to_string(dir.path().join("nix.log")).unwrap_or_default();
    assert!(
        !log.contains(" show "),
        "no_changes must not discover systems: {log}"
    );
    assert!(
        !log.contains(" eval "),
        "no_changes must not evaluate options: {log}"
    );

    // Dirty tree with equal-priority conflict: report failed, exit 1.
    std::fs::write(
        repo.join("flake.nix"),
        "{ outputs = { self }: { changed = true; }; }\n",
    )
    .unwrap();
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "check",
            "--flake",
            repo.to_str().unwrap(),
            "--path",
            "services.foo.enable",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1));
    let value = stdout_json(&output);
    assert_eq!(value["ok"], Value::Bool(true));
    assert_eq!(value["operation"], "config_check");
    let report = &value["data"]["report"];
    assert_eq!(report["status"], "failed");
    assert_eq!(
        report["systems"][0]["changes"][0]["state"]["kind"], "conflicting",
        "{value}"
    );
    assert_eq!(report["proof"]["value_paired"]["status"], "failed");

    // Invalid flake.lock: check reports failed exit 1 and leaves bytes intact.
    let dir2 = tempfile::tempdir().unwrap();
    let repo2 = seed_repo(dir2.path(), true);
    let fake2 = fake_nix_dir(dir2.path());
    write_script(&fake2, &fake_check_script(dir2.path(), &base_store));
    std::fs::write(repo2.join("flake.lock"), "not json").unwrap();
    std::fs::write(
        repo2.join("flake.nix"),
        "{ outputs = { self }: { changed = true; }; }\n",
    )
    .unwrap();
    let before = std::fs::read(repo2.join("flake.lock")).unwrap();
    let output = run_with_env(
        dir2.path(),
        &fake2,
        &[
            "--json",
            "config",
            "check",
            "--flake",
            repo2.to_str().unwrap(),
            "--path",
            "services.foo.enable",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1));
    let value = stdout_json(&output);
    assert_eq!(value["data"]["report"]["status"], "failed");
    assert_eq!(
        value["data"]["report"]["proof"]["schema_syntax"]["failures"][0]["code"],
        "lock_unusable"
    );
    assert_eq!(std::fs::read(repo2.join("flake.lock")).unwrap(), before);
    // explain on the same lock fails with config.lock_unusable (exit 2).
    let output = run_with_env(
        dir2.path(),
        &fake2,
        &[
            "--json",
            "config",
            "explain",
            "services.foo.enable",
            "--flake",
            repo2.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stdout_json(&output)["error"]["code"],
        "config.lock_unusable"
    );
    assert_eq!(std::fs::read(repo2.join("flake.lock")).unwrap(), before);
    let _ = &output;
}

#[test]
fn config_no_systems_is_typed_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seed_repo(dir.path(), true);
    let fake = fake_nix_dir(dir.path());
    let log = dir.path().join("nix.log");
    write_script(
        &fake,
        &format!(
            r#"printf '%s\n' "$*" >> "{log}"
if [ "$1" = "--version" ]; then printf 'nix (Lix, like Nix) 2.95.4\n';
elif [ "$1" = "flake" ] && [ "$2" = "metadata" ]; then printf '{{}}\n';
elif [ "$1" = "flake" ] && [ "$2" = "show" ]; then printf '{{}}\n';
else exit 2; fi"#,
            log = log.display()
        ),
    );
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "explain",
            "a.b",
            "--flake",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout_json(&output)["error"]["code"], "config.no_systems");
}

#[test]
fn capabilities_catalog_counts_follow_config_layer_gate() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seed_repo(dir.path(), true);
    let fake = fake_nix_dir(dir.path());
    write_script(&fake, &fake_explain_script(dir.path()));
    let home = dir.path().join("home");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let path = format!(
        "{}:{}",
        fake.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = nod()
        .current_dir(&repo)
        .args(["--json", "capabilities"])
        .env("PATH", &path)
        .env("HOME", &home)
        .env("NOD_STATE_DIR", &state)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    let operations = value["data"]["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 76);
    assert_eq!(operations[60]["id"], "config_check");
    assert_eq!(operations[61]["id"], "config_explain");
    assert_eq!(operations[62]["id"], "config_propose");
    assert_eq!(operations[63]["id"], "config_init");
    assert_eq!(operations[64]["id"], "config_commit");
    assert_eq!(operations[65]["id"], "config_freeze");
    assert_eq!(operations[66]["id"], "config_export");
    assert_eq!(operations[62]["effect"], "state_changing");
    assert_eq!(operations[62]["mcp_exposed"], false);
    assert_eq!(operations[60]["group"], "config");
    assert_eq!(operations[60]["effect"], "read_only");
    assert_eq!(
        operations[60]["annotations"]["read_only_hint"],
        Value::Bool(true)
    );
    for index in [62usize, 63, 64, 65] {
        assert_eq!(operations[index]["group"], "config");
        assert_eq!(operations[index]["effect"], "state_changing");
        assert_eq!(operations[index]["mcp_exposed"], false);
    }
    assert_eq!(operations[66]["group"], "config");
    assert_eq!(operations[66]["effect"], "read_only");
    assert_eq!(operations[66]["mcp_exposed"], true);
    assert_eq!(
        operations[66]["annotations"]["read_only_hint"],
        Value::Bool(true)
    );

    let disabled_repo = dir.path().join("disabled");
    std::fs::create_dir_all(&disabled_repo).unwrap();
    let output = nod()
        .current_dir(&disabled_repo)
        .args(["--json", "capabilities"])
        .env("PATH", &path)
        .env("HOME", &home)
        .env("NOD_STATE_DIR", &state)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_NODE_CONFIG")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        stdout_json(&output)["data"]["operations"]
            .as_array()
            .unwrap()
            .len(),
        69
    );
}

#[test]
fn config_propose_cli_validation_and_policy_before_write() {
    let dir = tempfile::tempdir().unwrap();
    let repo = seed_repo(dir.path(), true);
    let fake = fake_nix_dir(dir.path());
    write_script(&fake, &fake_explain_script(dir.path()));
    let log = dir.path().join("nix.log");
    let flake = repo.to_str().unwrap();

    // CLI value validation happens before any evaluation or write.
    for (args, expected_code) in [
        (
            vec![
                "--json",
                "config",
                "set",
                "services.foo.enable",
                "true",
                "--str",
                "true",
                "--on",
                "alpha",
                "--reason",
                "both",
                "--flake",
                flake,
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "config",
                "set",
                "services.foo.enable",
                "--on",
                "alpha",
                "--reason",
                "missing",
                "--flake",
                flake,
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "config",
                "set",
                "services.foo.enable",
                "{not-json",
                "--on",
                "alpha",
                "--reason",
                "bad-json",
                "--flake",
                flake,
            ],
            "invalid_input",
        ),
        (
            vec![
                "--json",
                "config",
                "set",
                "services..foo",
                "true",
                "--on",
                "alpha",
                "--reason",
                "bad-path",
                "--flake",
                flake,
            ],
            "config.invalid_path",
        ),
    ] {
        let output = run_with_env(dir.path(), &fake, &args, None);
        assert_eq!(output.status.code(), Some(2), "args: {args:?}");
        let value = stdout_json(&output);
        assert_eq!(value["error"]["code"], expected_code, "args: {args:?}");
    }

    let bad_file = dir.path().join("bad.json");
    std::fs::write(&bad_file, "not json").unwrap();
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "propose",
            "--file",
            bad_file.to_str().unwrap(),
            "--flake",
            flake,
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout_json(&output)["error"]["code"], "invalid_input");

    let unknown_field = dir.path().join("unknown.json");
    std::fs::write(
        &unknown_field,
        r#"{"changes":[],"reason":"probe","unexpected":true}"#,
    )
    .unwrap();
    let output = run_with_env(
        dir.path(),
        &fake,
        &[
            "--json",
            "config",
            "propose",
            "--file",
            unknown_field.to_str().unwrap(),
            "--flake",
            flake,
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout_json(&output)["error"]["code"], "invalid_input");
    assert!(!log.exists(), "validation must not spawn nix");

    // Policy deny, host-scoped allow and require_approval fail closed before
    // evaluation and before any write intent can be staged.
    let policy_dir = dir.path().join("policies");
    std::fs::create_dir_all(&policy_dir).unwrap();
    for (name, body, expected_code) in [
        (
            "deny.toml",
            "version = 1\ndefault = \"deny\"\n",
            "policy.denied",
        ),
        (
            "host-only.toml",
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"host\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\nscope = { hosts = [\"web-*\"] }\neffect = \"allow\"\n",
            "policy.denied",
        ),
        (
            "approval.toml",
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"require_approval\"\n",
            "policy.approval_required",
        ),
    ] {
        let policy_path = policy_dir.join(name);
        std::fs::write(&policy_path, body).unwrap();
        let calls_before = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        let output = run_with_env(
            dir.path(),
            &fake,
            &[
                "--json",
                "config",
                "set",
                "services.foo.enable",
                "true",
                "--on",
                "alpha",
                "--reason",
                "policy probe",
                "--flake",
                flake,
            ],
            Some(&policy_path),
        );
        assert_eq!(output.status.code(), Some(3), "policy {name}");
        let value = stdout_json(&output);
        assert_eq!(value["error"]["code"], expected_code, "policy {name}");
        let calls_after = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        assert_eq!(calls_before, calls_after, "policy {name} must not spawn nix");
        assert!(
            !repo.join("nod/intents").exists(),
            "policy {name} must not write intent files"
        );
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            status.stdout.is_empty(),
            "policy {name} must leave the repository clean: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
    assert!(!log.exists(), "policy refusals must not spawn nix");
}
