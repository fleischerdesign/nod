//! D2 CLI tests: node-config state binding for artifact commands and
//! distributed build status/cancel through the real `nod` binary.

use std::process::Command;

use serde_json::Value;

fn nod() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nod"))
}

fn stdout_json(output: &std::process::Output) -> Value {
    let text = String::from_utf8(stdout_json_lossy(output)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "expected one JSON line, got: {text}");
    serde_json::from_str(lines[0]).unwrap()
}

fn stdout_json_lossy(output: &std::process::Output) -> Vec<u8> {
    if output.stdout.is_empty() {
        panic!(
            "empty stdout; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output.stdout.clone()
}

fn sample_campaign(state_root: &std::path::Path, id: &str) {
    use nod::domain::build::descriptor::{
        ActionKind, AuthorityId, BuildRequirements, BuildSystemId, CampaignId, OutputName,
        PlatformLabel, StepId, VerificationMode,
    };
    use nod::domain::build::model::{
        ActionEnvelope, BuildAuthorityPolicy, BuildGraph, BuildOutputSpec, BuildStep, OutputRef,
        SourcePin,
    };
    use nod::domain::build::plan::{BuildPlan, BuildPlanLimits, BuildTrustPolicy};
    use nod::domain::build::state::BuildCampaignState;
    use nod::domain::ports::build::BuildCampaignStatePort;
    use nod::infrastructure::build::JsonBuildCampaignStore;
    use std::collections::BTreeMap;

    let adapter = BuildSystemId::parse("nix").unwrap();
    let source = SourcePin::pinned("rev-cli", None, Some("path:/flake".into())).unwrap();
    let step = BuildStep {
        id: StepId::parse("leaf").unwrap(),
        action: ActionEnvelope::new(
            adapter.clone(),
            ActionKind::parse("nix.derivation").unwrap(),
            1,
            b"leaf".to_vec(),
        )
        .unwrap(),
        inputs: Vec::new(),
        depends_on: Vec::new(),
        outputs: vec![BuildOutputSpec {
            name: OutputName::parse("out").unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        }],
        requirements: BuildRequirements::for_platform(PlatformLabel::parse("linux").unwrap()),
        metadata: BTreeMap::new(),
    };
    let graph = BuildGraph::new(
        source.clone(),
        adapter.clone(),
        "1",
        1,
        vec![step],
        vec![OutputRef {
            step_id: StepId::parse("leaf").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap();
    let plan = BuildPlan::new(
        source,
        adapter,
        "1",
        1,
        graph.digest.clone(),
        graph.targets.clone(),
        VerificationMode::TrustedBuilder,
        vec!["local".into()],
        Vec::new(),
        BuildTrustPolicy::default(),
        BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("coordinator").unwrap(),
            scope: Vec::new(),
            tenant: None,
            trust_domain: None,
        },
        BuildPlanLimits::default(),
        BTreeMap::new(),
    )
    .unwrap();
    let state = BuildCampaignState::from_plan(
        CampaignId::parse(id).unwrap(),
        &plan,
        &graph,
        1,
        nod::domain::time::from_unix_secs(1_700_000_000),
    )
    .unwrap();
    let store = JsonBuildCampaignStore::new(state_root);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        store.save(&state).await.unwrap();
    });
}

#[test]
fn store_serve_node_config_binds_configured_state_root() {
    let dir = tempfile::tempdir().unwrap();
    let state_root = dir.path().join("state");
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let config = dir.path().join("node.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[state]
root = "{}"

[artifacts]
enabled = true

[capabilities]
enabled = ["store.serve"]

[store.serve]
enabled = true
namespaces = ["default"]
"#,
            state_root.display()
        ),
    )
    .unwrap();
    let output = nod()
        .args([
            "--json",
            "store",
            "serve",
            "--node-config",
            config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
            "--path",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
        ])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !text.contains("/var/lib/nod"),
        "command must not touch the ambient default state dir: {text}"
    );
    assert!(
        state_root.join("private").is_dir() && state_root.join("shared").is_dir(),
        "configured state layout must be created at {}; output: {text}",
        state_root.display()
    );
    if !output.status.success() {
        let value = stdout_json(&output);
        assert_eq!(value["ok"], false);
        assert_ne!(
            value["error"]["message"],
            "cannot prepare state layout /var/lib/nod"
        );
    }
}

#[test]
fn build_plan_and_status_and_cancel_cli_flags_use_node_config_state() {
    let dir = tempfile::tempdir().unwrap();
    let state_root = dir.path().join("state");
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    let config = dir.path().join("node.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[state]
root = "{}"

[capabilities]
enabled = ["exec.status"]
"#,
            state_root.display()
        ),
    )
    .unwrap();
    sample_campaign(&state_root, "cli-campaign");

    let status = nod()
        .args([
            "--json",
            "build",
            "--status",
            "--campaign",
            "cli-campaign",
            "--node-config",
            config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value = stdout_json(&status);
    assert_eq!(value["operation"], "build_status");
    assert_eq!(value["data"]["campaigns"][0]["campaign_id"], "cli-campaign");
    assert_eq!(value["data"]["campaigns"][0]["phase"], "planned");

    let cancel = nod()
        .args([
            "--json",
            "build",
            "--cancel",
            "--campaign",
            "cli-campaign",
            "--reason",
            "operator stop",
            "--node-config",
            config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cancel.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cancel.stderr)
    );
    let value = stdout_json(&cancel);
    assert_eq!(value["operation"], "build_cancel");
    assert_eq!(value["data"]["cancelled"], true);
    assert_eq!(value["data"]["campaign"]["phase"], "cancelled");

    let status = nod()
        .args([
            "--json",
            "build",
            "--status",
            "--campaign",
            "cli-campaign",
            "--node-config",
            config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(status.status.success());
    let value = stdout_json(&status);
    assert_eq!(value["data"]["campaigns"][0]["phase"], "cancelled");

    // --plan is classified as the read-only catalog build_plan operation.
    let plan = nod()
        .args([
            "--json",
            "build",
            "--plan",
            "--node-config",
            config.to_str().unwrap(),
            "--flake",
            flake.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let value = stdout_json(&plan);
    if plan.status.success() {
        assert_eq!(value["operation"], "build_plan");
    } else {
        // The minimal flake has no Nix input; any failure must still be a
        // typed plan preview failure rather than a policy misclassification.
        assert_eq!(value["operation"], "build_plan");
        assert!(value["ok"] == false);
    }
}
