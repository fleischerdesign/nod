//! CLI tests for customer-held authority status/verify and local signing tools.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn nod() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nod"))
}

fn allow_command(root: &Path) -> Command {
    let mut command = nod();
    command.arg("--policy").arg(root.join("policy.toml"));
    command
}

fn stdout_json(output: &Output) -> Value {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "expected one JSON line, got: {text}");
    serde_json::from_str(lines[0]).expect("stdout is JSON")
}

fn keygen(dir: &Path, name: &str) -> (String, String, std::path::PathBuf, std::path::PathBuf) {
    let key_path = dir.join(format!("{name}.key.json"));
    let public_path = dir.join(format!("{name}.pub"));
    let output = allow_command(dir)
        .args([
            "--json",
            "authority",
            "keygen",
            "--key-out",
            key_path.to_str().unwrap(),
            "--public-key-out",
            public_path.to_str().unwrap(),
            "--label",
            name,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "keygen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(&output);
    assert_eq!(value["ok"], true);
    let public_key = value["data"]["public_key"].as_str().unwrap().to_string();
    assert_eq!(public_key.len(), 64);
    let public_file = fs::read_to_string(&public_path).unwrap();
    assert_eq!(public_file.trim(), public_key);
    let key_meta = fs::metadata(&key_path).unwrap();
    assert_eq!(key_meta.permissions().mode() & 0o777, 0o600);
    let public_meta = fs::metadata(&public_path).unwrap();
    assert_eq!(public_meta.permissions().mode() & 0o777, 0o644);
    let key_json: Value = serde_json::from_slice(&fs::read(&key_path).unwrap()).unwrap();
    assert_eq!(key_json["schema"], "nod-authorization-key/v1");
    assert_eq!(key_json["algorithm"], "ed25519");
    assert_eq!(key_json["public_key"], public_key);
    assert_eq!(key_json["secret_key"].as_str().unwrap().len(), 64);
    // The private key bytes never appear in command output.
    let secret = key_json["secret_key"].as_str().unwrap().to_string();
    assert!(!String::from_utf8_lossy(&output.stdout).contains(&secret));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&secret));
    (public_key, secret, key_path, public_path)
}

fn local_hostname() -> String {
    hostname::get()
        .map(|name| name.to_string_lossy().to_string())
        .expect("hostname available")
}

fn node_config(
    dir: &Path,
    local_id: &str,
    coordinator_id: &str,
    customer_pub: &str,
    backup_pub: &str,
) -> std::path::PathBuf {
    let state_dir = dir.join("target-state");
    let path = dir.join("node.toml");
    fs::write(
        &path,
        format!(
            r#"
[identity]
node_id = "{local_id}"

[state]
root = "{}"

[transport.iroh]
enabled = true

[capabilities]
enabled = ["desired.gitops", "store.pull", "exec.activate", "exec.rollback", "exec.health", "exec.status"]

[gitops.pull]
enabled = true
actions = ["switch"]

[authority]
kind = "customer_held"
coordinator_node_id = "{coordinator_id}"
authorization_keys = ["{customer_pub}", "{backup_pub}"]
max_validity_days = 30
"#,
            state_dir.display()
        ),
    )
    .unwrap();
    path
}

#[test]
fn authority_keygen_sign_statement_verify_and_secrets_never_exposed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("policy.toml"),
        "version = 1\ndefault = \"allow\"\n",
    )
    .unwrap();
    let nod = || allow_command(root);
    let (customer_pub, customer_secret, customer_key, _) = keygen(root, "customer");
    let (backup_pub, _, _, _) = keygen(root, "backup");
    let (builder_pub, _, builder_key, _) = keygen(root, "builder");

    // keygen refuses overwrite.
    let overwrite = nod()
        .args([
            "authority",
            "keygen",
            "--key-out",
            customer_key.to_str().unwrap(),
            "--public-key-out",
            root.join("other.pub").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!overwrite.status.success());
    assert!(!String::from_utf8_lossy(&overwrite.stdout).contains(&customer_secret));

    let hostname = local_hostname();
    let closure = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target";
    let digest = "a".repeat(64);
    let issued = nod::domain::time::now().timestamp();
    let draft = serde_json::json!({
        "schema_version": 1,
        "statement_id": "statement-cli",
        "builder": { "node_id": builder_pub, "label": "cli builder" },
        "issued_at": nod::domain::time::from_unix_secs((issued - 10).max(0) as u64),
        "tenant": null,
        "trust_domain": null,
        "revision": "rev-cli",
        "summary": "updates the test target",
        "prepared_by": "cli-test",
        "actions": ["switch"],
        "targets": [{
            "target_host": hostname,
            "closure": closure,
            "closure_digest": digest,
        }],
        "checks": [{"name": "build", "status": "passed", "detail": "ok"}],
        "undo": {"available": true, "description": "previous generation"},
        "signatures": [],
    });
    let draft_path = root.join("draft.json");
    fs::write(&draft_path, serde_json::to_vec_pretty(&draft).unwrap()).unwrap();
    let statement_path = root.join("statement.json");
    let signed_statement = nod()
        .args([
            "authority",
            "statement-sign",
            "--draft",
            draft_path.to_str().unwrap(),
            "--key",
            builder_key.to_str().unwrap(),
            "--out",
            statement_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        signed_statement.status.success(),
        "statement-sign failed: {}",
        String::from_utf8_lossy(&signed_statement.stderr)
    );
    let statement_text = fs::read_to_string(&statement_path).unwrap();
    assert!(!statement_text.contains(&customer_secret));

    // Tampered statement is rejected (signature_invalid) and no output is written.
    let mut tampered: Value = serde_json::from_str(&statement_text).unwrap();
    tampered["summary"] = Value::String("changed after signing".into());
    let tampered_path = root.join("tampered.json");
    fs::write(
        &tampered_path,
        serde_json::to_vec_pretty(&tampered).unwrap(),
    )
    .unwrap();
    let tampered_out = root.join("tampered-auth.json");
    let rejected = nod()
        .args([
            "--json",
            "authority",
            "sign",
            "--statement",
            tampered_path.to_str().unwrap(),
            "--key",
            customer_key.to_str().unwrap(),
            "--builder-key",
            &builder_pub,
            "--release",
            "1",
            "--out",
            tampered_out.to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(3));
    let rejected_json = stdout_json(&rejected);
    assert_eq!(
        rejected_json["error"]["code"],
        "authorization.signature_invalid"
    );
    assert!(!tampered_out.exists());

    // Unpinned builder key is rejected.
    let wrong_builder = nod::domain::identity::NodeKeypair::from_secret_bytes([222; 32])
        .node_id()
        .to_hex();
    let unpinned = nod()
        .args([
            "--json",
            "authority",
            "sign",
            "--statement",
            statement_path.to_str().unwrap(),
            "--key",
            customer_key.to_str().unwrap(),
            "--builder-key",
            &wrong_builder,
            "--release",
            "1",
            "--out",
            root.join("unpinned.json").to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(unpinned.status.code(), Some(3));
    assert_eq!(
        stdout_json(&unpinned)["error"]["code"],
        "authorization.signer_unauthorized"
    );

    // Non-TTY without --yes is refused; validity shorter than offline window refused.
    let no_yes = nod()
        .args([
            "authority",
            "sign",
            "--statement",
            statement_path.to_str().unwrap(),
            "--key",
            customer_key.to_str().unwrap(),
            "--builder-key",
            &builder_pub,
            "--release",
            "1",
            "--out",
            root.join("no-yes.json").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!no_yes.status.success());
    assert!(!root.join("no-yes.json").exists());
    let short_window = nod()
        .args([
            "authority",
            "sign",
            "--statement",
            statement_path.to_str().unwrap(),
            "--key",
            customer_key.to_str().unwrap(),
            "--builder-key",
            &builder_pub,
            "--release",
            "1",
            "--valid-days",
            "2",
            "--expected-offline-days",
            "5",
            "--out",
            root.join("short.json").to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(short_window.status.code(), Some(3));
    assert!(!root.join("short.json").exists());

    // Group-readable private key is refused.
    let insecure_copy = root.join("insecure.key.json");
    fs::copy(&customer_key, &insecure_copy).unwrap();
    fs::set_permissions(&insecure_copy, fs::Permissions::from_mode(0o644)).unwrap();
    let insecure = nod()
        .args([
            "authority",
            "sign",
            "--statement",
            statement_path.to_str().unwrap(),
            "--key",
            insecure_copy.to_str().unwrap(),
            "--builder-key",
            &builder_pub,
            "--release",
            "1",
            "--out",
            root.join("insecure.json").to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(!insecure.status.success());
    assert!(!String::from_utf8_lossy(&insecure.stdout).contains(&customer_secret));
    assert!(!String::from_utf8_lossy(&insecure.stderr).contains(&customer_secret));

    // Valid signing.
    let authorization_path = root.join("authorization.json");
    let signed = nod()
        .args([
            "--json",
            "authority",
            "sign",
            "--statement",
            statement_path.to_str().unwrap(),
            "--key",
            customer_key.to_str().unwrap(),
            "--builder-key",
            &builder_pub,
            "--release",
            "1",
            "--valid-days",
            "30",
            "--out",
            authorization_path.to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(
        signed.status.success(),
        "sign failed: {}",
        String::from_utf8_lossy(&signed.stderr)
    );
    let signed_json = stdout_json(&signed);
    assert_eq!(signed_json["operation"], "authority_sign");
    assert_eq!(signed_json["data"]["release"], 1);
    assert_eq!(
        signed_json["data"]["authorization_digest"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    let auth_text = fs::read_to_string(&authorization_path).unwrap();
    for text in [
        auth_text.clone(),
        String::from_utf8_lossy(&signed.stdout).to_string(),
        String::from_utf8_lossy(&signed.stderr).to_string(),
        fs::read_to_string(&statement_path).unwrap(),
    ] {
        assert!(
            !text.contains(&customer_secret),
            "private key leaked: {text}"
        );
    }
    let authorization: Value = serde_json::from_str(&auth_text).unwrap();
    assert_eq!(authorization["release"], 1);
    assert_eq!(authorization["signatures"].as_array().unwrap().len(), 1);
    assert_eq!(authorization["signatures"][0]["signer"], customer_pub);

    // Local node config + offline verify.
    let local = nod::domain::identity::NodeKeypair::from_secret_bytes([230; 32])
        .node_id()
        .to_hex();
    let coordinator = nod::domain::identity::NodeKeypair::from_secret_bytes([231; 32])
        .node_id()
        .to_hex();
    let config_path = node_config(root, &local, &coordinator, &customer_pub, &backup_pub);
    let private_dir = root.join("target-state").join("private");
    fs::create_dir_all(&private_dir).unwrap();
    let node_key_path = private_dir.join("node.key");
    fs::write(&node_key_path, [230u8; 32]).unwrap();
    fs::set_permissions(&node_key_path, fs::Permissions::from_mode(0o600)).unwrap();
    let flake = root.join("flake");
    fs::create_dir_all(&flake).unwrap();
    fs::write(
        flake.join("flake.nix"),
        "{ inputs = {}; outputs = { self }: { nixosConfigurations = {}; }; }\n",
    )
    .unwrap();
    let verified = nod()
        .args([
            "--json",
            "authority",
            "verify",
            "--document",
            authorization_path.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            config_path.to_str().unwrap(),
        ])
        .env("NOD_STATE_DIR", root.join("target-state"))
        .output()
        .unwrap();
    assert!(
        verified.status.success(),
        "verify failed: stdout={} stderr={}",
        String::from_utf8_lossy(&verified.stdout),
        String::from_utf8_lossy(&verified.stderr)
    );
    let verified_json = stdout_json(&verified);
    assert_eq!(verified_json["operation"], "release_authorization_verify");
    assert_eq!(verified_json["data"]["valid"], true);
    assert_eq!(verified_json["data"]["release"], 1);
    assert!(!String::from_utf8_lossy(&verified.stdout).contains(&customer_secret));

    // Status via catalog envelope reports disabled/empty before state, then seeded floor.
    let status = nod()
        .args([
            "--json",
            "authority",
            "status",
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            config_path.to_str().unwrap(),
        ])
        .env("NOD_STATE_DIR", root.join("target-state"))
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_json = stdout_json(&status);
    assert_eq!(status_json["operation"], "release_authorization_status");
    assert_eq!(status_json["data"]["enabled"], true);
    assert_eq!(status_json["data"]["authorization_keys"][0], customer_pub);
    assert_eq!(status_json["data"]["state_schema_version"], 1);
    assert!(!String::from_utf8_lossy(&status.stdout).contains(&customer_secret));

    // Seed state with release 1 and verify replay/equal ordering metadata.
    let parsed = nod::domain::release_authorization::parse_authorization_bytes(
        &fs::read(&authorization_path).unwrap(),
    )
    .unwrap();
    let state_now = nod::domain::time::now();
    let mut state = nod::domain::release_authorization::ReleaseAuthorizationState::new(
        hostname.clone(),
        state_now,
    );
    let policy = nod::domain::release_authorization::AuthorizationPolicy {
        keys: vec![
            nod::domain::release_authorization::AuthorizationKeyId::parse_hex(&customer_pub)
                .unwrap(),
        ],
        max_validity_days: 30,
        tenant: None,
        trust_domain: None,
    };
    let verified_auth = parsed.verify_document(&policy, state_now).unwrap();
    let binding = parsed.binding_for(&hostname).unwrap();
    state.record_acceptance(&parsed, &verified_auth, binding, state_now);
    let state_store = nod::infrastructure::state::PrivateReleaseAuthorizationStore::new(
        &root.join("target-state"),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use nod::domain::ports::release_authorization::ReleaseAuthorizationStatePort;
            state_store.save(&state).await.unwrap();
        });
    let status = nod()
        .args([
            "--json",
            "authority",
            "status",
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            config_path.to_str().unwrap(),
        ])
        .env("NOD_STATE_DIR", root.join("target-state"))
        .output()
        .unwrap();
    assert!(status.status.success());
    let status_json = stdout_json(&status);
    assert_eq!(status_json["data"]["highest_release"], 1);
    assert_eq!(
        status_json["data"]["highest_release_binding"]["closure"],
        closure
    );
    assert!(
        status_json["data"]["last_authorization"]["authorization_id"]
            .as_str()
            .unwrap()
            .starts_with("release-1-")
    );
}
