//! Ignored real-Nix end-to-end flow for CFG-4a (spec §19): adopt an existing
//! repository, verify the anchor, propose/commit/undo intents, freeze and
//! export, compare against a hand-written equivalent and keep flake.lock
//! unchanged. Run with `--ignored --nocapture`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nod_application::config_layer::ConfigLayerService;
use nod_application::use_cases::commit_config::{self, CommitRequest};
use nod_application::use_cases::export_config::{self, ExportRequest};
use nod_application::use_cases::freeze_config::{self, FreezeRequest};
use nod_application::use_cases::init_config::{self, InitRequest};
use nod_application::use_cases::propose_config::{self, ProposeRequest};
use nod_domain::config_intent::{
    derive_id, IntentChange, IntentDocument, IntentOp, IntentScope, IntentValue, ProposeOutcome,
};
use nod_domain::config_layer::{EvalLimits, OptionPath, RedactionRules};
use nod_domain::config_workspace::InitOutcome;
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_infrastructure::config_layer::{
    GitEvidenceStore, GitIntentRepo, GitSourceFetch, InMemoryEvalCache, NixCliEvaluation,
    NixOsSurfaceAdapter,
};

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8_lossy(&output.stdout).to_string()
}

const FLAKE_NIX: &str = r#"{
  description = "existing-repo e2e fixture";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      hosts = import ./hosts.nix;
      mkSystem = import ./lib/mk-system.nix;
      scanned = map (name: import (./modules + "/${name}"))
        (builtins.attrNames (builtins.readDir ./modules));
    in {
      nixosConfigurations = builtins.mapAttrs
        (name: host: mkSystem { inherit lib name host scanned; })
        hosts;
    };
}
"#;

const HOSTS_NIX: &str = r#"{
  alpha = { label = "a"; };
  beta = { label = "b"; };
}
"#;

const OPTIONS_NIX: &str = r#"{ lib, config, name, ... }: {
  options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
  options.optScalar = lib.mkOption { type = lib.types.str; default = "default"; };
  options.optList = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
  options.optAttrs = lib.mkOption { type = lib.types.attrsOf lib.types.str; default = { }; };
  options.optShadowed = lib.mkOption { type = lib.types.str; default = "default"; };
  options.optLocked = lib.mkOption { type = lib.types.str; default = "default"; };
  options.optConflict = lib.mkOption { type = lib.types.str; default = "default"; };
  options.system.build.toplevel = lib.mkOption { type = lib.types.unspecified; };
  config.optScalar = lib.mkDefault "hand";
  config.optList = [ "base" ];
  config.optAttrs = { base = "0"; };
  config.optShadowed = lib.mkOverride 75 "hand";
  config.optLocked = lib.mkForce "locked";
  config.optConflict = "hand";
  config.system.build.toplevel = builtins.derivation {
    name = "existing-repo-${name}";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "touch $out" ];
    summary = builtins.toJSON {
      inherit (config) optBool optScalar optList optAttrs optShadowed optLocked optConflict;
    };
  };
}
"#;

const SCANNED_NIX: &str = r#"{ host, ... }: {
  config.optAttrs = { host = host.label; };
}
"#;

const BUILDER_UNANCHORED: &str = r#"{ lib, name, host, scanned }:
lib.evalModules {
  specialArgs = { inherit name host; };
  modules = [ ./options.nix ] ++ scanned;
}
"#;

const BUILDER_ANCHORED: &str = r#"{ lib, name, host, scanned }:
lib.evalModules {
  specialArgs = { inherit name host; };
  modules = [
    ./options.nix
    (import ../nod/loader.nix { system = name; })
  ] ++ scanned;
}
"#;

const HAND_NIX: &str = r#"{ lib, name, ... }: {
  config = lib.optionalAttrs (name == "alpha") {
    optScalar = "intent";
    optBool = true;
    optList = lib.mkOrder 1500 [ "alpha" ];
  };
}
"#;

fn service() -> ConfigLayerService {
    let limits = EvalLimits::default();
    let evaluation = Arc::new(
        NixCliEvaluation::new(
            limits.clone(),
            Some(RedactionRules::default()),
            "nod/intents",
        )
        .with_binary("nix"),
    );
    let adapter: Arc<dyn SurfaceAdapterPort> = Arc::new(
        NixOsSurfaceAdapter::new(evaluation).with_cache(Arc::new(InMemoryEvalCache::new())),
    );
    let source_fetch = Arc::new(GitSourceFetch::new("nod/intents"));
    let intent_repo = Arc::new(GitIntentRepo::new("nod/intents"));
    let evidence_store = Arc::new(GitEvidenceStore::new());
    ConfigLayerService::new(source_fetch, vec![adapter], "nod/intents", limits)
        .with_intent_repo(intent_repo)
        .with_evidence_store(evidence_store)
        .with_redaction_rules(RedactionRules::default())
}

fn write_existing_repo(repo: &Path) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(repo.join("flake.nix"), FLAKE_NIX).unwrap();
    std::fs::write(repo.join("hosts.nix"), HOSTS_NIX).unwrap();
    std::fs::create_dir_all(repo.join("lib")).unwrap();
    std::fs::write(repo.join("lib/options.nix"), OPTIONS_NIX).unwrap();
    std::fs::write(repo.join("lib/mk-system.nix"), BUILDER_UNANCHORED).unwrap();
    std::fs::create_dir_all(repo.join("modules")).unwrap();
    std::fs::write(repo.join("modules/scanned.nix"), SCANNED_NIX).unwrap();
    std::fs::write(repo.join(".nod.toml"), "[config_layer]\nenabled = true\n").unwrap();
    git(
        repo,
        &[
            "add",
            "flake.nix",
            "flake.lock",
            "hosts.nix",
            "lib",
            "modules",
            ".nod.toml",
        ],
    );
    git(repo, &["commit", "-qm", "initial existing repo"]);
}

fn find_on_path(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("required executable `{name}` not found on PATH");
}

fn clean_nodless_bin() -> tempfile::TempDir {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    for name in ["nix", "git", "sh", "bash"] {
        let source = find_on_path(name);
        symlink(&source, dir.path().join(name)).unwrap();
    }
    assert!(!dir.path().join("nod").exists());
    dir
}

fn nix_eval_drv(repo: &Path, system: &str) -> String {
    let clean_bin = clean_nodless_bin();
    let reference = format!(
        "{}#nixosConfigurations.{}.config.system.build.toplevel.drvPath",
        repo.display(),
        system
    );
    let output = Command::new(clean_bin.path().join("nix"))
        .args([
            "eval",
            "--raw",
            "--no-update-lock-file",
            "--no-write-lock-file",
            &reference,
        ])
        .env("PATH", clean_bin.path())
        .env_remove("NOD_NODE_CONFIG")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "nix eval failed for {reference}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn intent_document(
    id_op: IntentOp,
    path: &[&str],
    data: serde_json::Value,
    systems: &[&str],
) -> IntentDocument {
    let path = OptionPath::new(path.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    let scope = IntentScope::new(systems.iter().map(|s| s.to_string()).collect());
    IntentDocument {
        schema_version: 1,
        id: derive_id(id_op, &path, &scope),
        surface: "nixos".into(),
        scope,
        path: Some(path),
        op: id_op,
        value: Some(IntentValue::literal(data)),
        reason: "e2e proposal".into(),
        actor: "user:e2e".into(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    }
}

fn combined_changes() -> Vec<IntentChange> {
    vec![
        IntentChange::Upsert(intent_document(
            IntentOp::Set,
            &["optBool"],
            serde_json::json!(true),
            &["alpha"],
        )),
        IntentChange::Upsert(intent_document(
            IntentOp::Add,
            &["optList"],
            serde_json::json!(["alpha"]),
            &["alpha"],
        )),
        IntentChange::Upsert(intent_document(
            IntentOp::Override,
            &["optScalar"],
            serde_json::json!("intent"),
            &["alpha"],
        )),
    ]
}

fn write_hand_repo(source: &Path, hand: &Path) {
    std::fs::create_dir_all(hand.join("lib")).unwrap();
    std::fs::create_dir_all(hand.join("modules")).unwrap();
    for file in [
        "flake.nix",
        "flake.lock",
        "hosts.nix",
        "modules/scanned.nix",
    ] {
        std::fs::copy(source.join(file), hand.join(file)).unwrap();
    }
    std::fs::write(hand.join("lib/options.nix"), OPTIONS_NIX).unwrap();
    std::fs::write(hand.join("lib/hand.nix"), HAND_NIX).unwrap();
    std::fs::write(
        hand.join("lib/mk-system.nix"),
        r#"{ lib, name, host, scanned }:
lib.evalModules {
  specialArgs = { inherit name host; };
  modules = [ ./options.nix ./hand.nix ] ++ scanned;
}
"#,
    )
    .unwrap();
}

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_existing_repo_init_verify_propose_commit_undo_freeze_export() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_existing_repo(repo);
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    let service = service();

    // 1. Init scaffold (loader + .gitkeep), staged only.
    let init = init_config::execute(
        &service,
        InitRequest {
            repo: repo.to_path_buf(),
            verify: false,
            base: None,
            dry_run: false,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(init.outcome, InitOutcome::Kept, "{init:?}");
    assert!(init.gate.satisfied, "{:?}", init.gate.blocking);
    assert!(repo.join("nod/loader.nix").is_file());
    assert!(repo.join("nod/intents/.gitkeep").is_file());
    assert!(init.guidance.iter().any(|g| g.system == "alpha"));

    // 2. Scripted anchor edit: builder argument anchor (system = name).
    std::fs::write(repo.join("lib/mk-system.nix"), BUILDER_ANCHORED).unwrap();
    git(repo, &["add", "-A"]);

    // 3. Read-only verify: coverage complete and inert proof holds.
    let verify = init_config::execute(
        &service,
        InitRequest {
            repo: repo.to_path_buf(),
            verify: true,
            base: None,
            dry_run: false,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(verify.outcome, InitOutcome::Verified, "{verify:?}");
    assert!(verify.gate.satisfied, "{:?}", verify.gate.blocking);
    assert!(verify.systems.iter().all(|system| system.inert));
    assert!(verify
        .systems
        .iter()
        .all(|system| system.marker_candidate.as_deref() == Some(&[][..])));
    assert!(verify
        .systems
        .iter()
        .all(|system| system.marker_control.as_deref() == Some(&[][..])));
    // The hand commit of scaffold + anchor edit keeps working tree clean.
    git(repo, &["commit", "-qm", "adopt nod layout and anchor"]);

    // Base drvPath before intents (loader + anchor only).
    let base_alpha = nix_eval_drv(repo, "alpha");
    let base_beta = nix_eval_drv(repo, "beta");

    // 4. Pre-write refusals and conflict revert leave the clean tree intact.
    let shadowed = intent_document(
        IntentOp::Set,
        &["optShadowed"],
        serde_json::json!("x"),
        &["alpha"],
    );
    let error = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![IntentChange::Upsert(shadowed).into()],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "shadowed".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.shadowed_by_hand");
    let locked = intent_document(
        IntentOp::Set,
        &["optLocked"],
        serde_json::json!("x"),
        &["alpha"],
    );
    let error = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![IntentChange::Upsert(locked).into()],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "locked".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.locked_by_hand");
    let conflict = intent_document(
        IntentOp::Set,
        &["optConflict"],
        serde_json::json!("intent"),
        &["alpha"],
    );
    let reverted = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![IntentChange::Upsert(conflict).into()],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "conflict".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        reverted.outcome,
        ProposeOutcome::Reverted,
        "{:?}",
        reverted.gate
    );
    assert!(git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());

    // 5. Combined set/add/override proposal kept with evidence, then commit.
    let proposal = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: combined_changes().into_iter().map(Into::into).collect(),
            dry_run: false,
            surface: None,
            undo: None,
            reason: "e2e intent change".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        proposal.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        proposal.gate
    );
    assert!(proposal.evidence.recorded);
    assert!(proposal.evidence.committable);
    let first_digest = proposal.proposal_digest.as_str().to_string();
    let commit = commit_config::execute(
        &service,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: Some(first_digest),
            branch: None,
            message: Some("e2e apply intents".into()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert!(commit.restored);
    assert_eq!(
        git_stdout(repo, &["show", "-s", "--format=%s", &commit.commit]).trim(),
        "e2e apply intents"
    );
    assert!(git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());

    // Plain nix eval at committed revision with nod absent from PATH == hand.
    let intent_alpha = nix_eval_drv(repo, "alpha");
    let intent_beta = nix_eval_drv(repo, "beta");
    let hand_dir = tempfile::tempdir().unwrap();
    let hand = hand_dir.path();
    write_hand_repo(repo, hand);
    assert_eq!(intent_alpha, nix_eval_drv(hand, "alpha"));
    assert_eq!(intent_beta, nix_eval_drv(hand, "beta"));

    // 6. Undo the intent commit through the proposal pipeline and commit.
    let undo_proposal = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: Vec::new(),
            dry_run: false,
            surface: None,
            undo: Some("HEAD".into()),
            reason: "e2e undo".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        undo_proposal.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        undo_proposal.gate
    );
    assert_eq!(
        undo_proposal.undo_of.as_deref(),
        Some(commit.commit.as_str())
    );
    assert!(undo_proposal.evidence.recorded);
    let undo_commit = commit_config::execute(
        &service,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: Some(undo_proposal.proposal_digest.as_str().to_string()),
            branch: None,
            message: Some("e2e undo intents".into()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert!(git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());
    assert!(
        git_stdout(repo, &["show", "--stat", "--format=", &undo_commit.commit])
            .contains("nod/intents")
    );
    assert_eq!(nix_eval_drv(repo, "alpha"), base_alpha);
    assert_eq!(nix_eval_drv(repo, "beta"), base_beta);

    // 7. Re-apply the intents and commit them (clean evidence-based branch).
    let proposal = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: combined_changes().into_iter().map(Into::into).collect(),
            dry_run: false,
            surface: None,
            undo: None,
            reason: "e2e reapply intents".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        proposal.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        proposal.gate
    );
    commit_config::execute(
        &service,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: Some(proposal.proposal_digest.as_str().to_string()),
            branch: None,
            message: None,
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(nix_eval_drv(repo, "alpha"), intent_alpha);
    assert_eq!(nix_eval_drv(repo, "beta"), intent_beta);

    // 8. Export read-only equals the frozen file written by freeze.
    let export = export_config::execute(
        &service,
        ExportRequest {
            repo: repo.to_path_buf(),
            system: None,
            out: None,
            force: false,
            intents: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(export.systems, vec!["alpha", "beta"]);
    assert!(export.nix.starts_with("# nod frozen module v1"));
    let freeze = freeze_config::execute(
        &service,
        FreezeRequest {
            repo: repo.to_path_buf(),
            reason: "e2e freeze".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(freeze.outcome, ProposeOutcome::Kept, "{:?}", freeze.gate);
    assert!(freeze.gate.satisfied, "{:?}", freeze.gate.blocking);
    let loader_after = std::fs::read_to_string(repo.join("nod/loader.nix")).unwrap();
    assert_eq!(loader_after, export.nix);
    assert!(!repo
        .join("nod/intents")
        .join(format!(
            "{}.json",
            derive_id(
                IntentOp::Set,
                &OptionPath::new(vec!["optBool".into()]).unwrap(),
                &IntentScope::new(vec!["alpha".into()]),
            )
        ))
        .exists());
    // Frozen working tree evaluates to the same drvPath as the intent build.
    assert_eq!(nix_eval_drv(repo, "alpha"), intent_alpha);
    assert_eq!(nix_eval_drv(repo, "beta"), intent_beta);
    // flake.lock never changed.
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);
}
