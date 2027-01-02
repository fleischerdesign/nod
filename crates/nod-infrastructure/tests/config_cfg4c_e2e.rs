//! Ignored real-Nix end-to-end flow for CFG-4c: adopt claim, release/detach
//! through the verified patch path, config_gate, source-coupled freeze and
//! nodless plain evaluation on a source-coupled fixture.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nod_application::config_layer::ConfigLayerService;
use nod_application::use_cases::commit_config::{self, CommitRequest};
use nod_application::use_cases::freeze_config::{self, FreezeRequest};
use nod_application::use_cases::gate_config::{self, GateRequest};
use nod_application::use_cases::handover_config::{self, HandoverRequest};
use nod_application::use_cases::init_config::{self, InitRequest};
use nod_application::use_cases::propose_config::{self, ProposeChange, ProposeRequest};
use nod_domain::config_handover::HandoverKind;
use nod_domain::config_intent::{IntentId, ProposeOutcome};
use nod_domain::config_layer::{EvalLimits, OptionPath, RedactionRules};
use nod_domain::config_workspace::InitOutcome;
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_infrastructure::config_layer::{
    AtermDerivationGraph, GitEvidenceStore, GitIntentRepo, GitSourceFetch, InMemoryEvalCache,
    NixCliEvaluation, NixOsSurfaceAdapter,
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

fn git_diff(repo: &Path, path: &str) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["diff", "--no-color", "--", path])
        .output()
        .unwrap();
    assert!(output.status.success(), "git diff {path}");
    assert!(!output.stdout.is_empty(), "empty diff for {path}");
    output.stdout
}

const FLAKE_NIX: &str = r#"{
  description = "cfg4c e2e source-coupled fixture";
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
        (name: host: mkSystem { inherit lib name host scanned self; })
        hosts;
    };
}
"#;

const HOSTS_NIX: &str = r#"{
  alpha = { label = "a"; };
  beta = { label = "b"; };
}
"#;

const OPTIONS_NIX: &str = r#"{ lib, config, name, self, ... }: {
  options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
  options.optAdopt = lib.mkOption { type = lib.types.str; default = "default"; };
  options.system.build.toplevel = lib.mkOption { type = lib.types.unspecified; };
  config.optBool = false;
  config.optAdopt = "hand-value";
  config.system.build.toplevel = builtins.derivation {
    name = "cfg4c-${name}";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "touch $out" ];
    summary = builtins.toJSON {
      inherit (config) optBool optAdopt;
      source = "${self.outPath}";
    };
  };
}
"#;

const HAND_NIX: &str = r#"{ ... }: { }
"#;

const MK_UNANCHORED: &str = r#"{ lib, name, host, scanned, self }:
lib.evalModules {
  specialArgs = { inherit name host self; };
  modules = [ ./options.nix ./hand.nix ] ++ scanned;
}
"#;

const MK_ANCHORED: &str = r#"{ lib, name, host, scanned, self }:
lib.evalModules {
  specialArgs = { inherit name host self; };
  modules = [
    ./options.nix
    ./hand.nix
    (import ../nod/loader.nix { system = name; })
  ] ++ scanned;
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
        .with_derivation_graph(Arc::new(AtermDerivationGraph::new()))
        .with_redaction_rules(RedactionRules::default())
}

fn write_fixture(repo: &Path) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(repo.join("flake.nix"), FLAKE_NIX).unwrap();
    std::fs::write(repo.join("hosts.nix"), HOSTS_NIX).unwrap();
    std::fs::create_dir_all(repo.join("lib")).unwrap();
    std::fs::write(repo.join("lib/options.nix"), OPTIONS_NIX).unwrap();
    std::fs::write(repo.join("lib/hand.nix"), HAND_NIX).unwrap();
    std::fs::write(repo.join("lib/mk-system.nix"), MK_UNANCHORED).unwrap();
    std::fs::create_dir_all(repo.join("modules")).unwrap();
    std::fs::write(
        repo.join("modules/scanned.nix"),
        "{ ... }: { config.optBool = false; }\n",
    )
    .unwrap();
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
    git(repo, &["commit", "-qm", "initial source-coupled repo"]);
}

async fn init_and_anchor(service: &ConfigLayerService, repo: &Path) {
    let init = init_config::execute(
        service,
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
    std::fs::write(repo.join("lib/mk-system.nix"), MK_ANCHORED).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "adopt nod layout and anchor"]);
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

fn nix_eval_drv(repo: &Path, system: &str) -> String {
    use std::os::unix::fs::symlink;
    let clean_bin = tempfile::tempdir().unwrap();
    for name in ["nix", "git", "sh", "bash"] {
        symlink(find_on_path(name), clean_bin.path().join(name)).unwrap();
    }
    assert!(!clean_bin.path().join("nod").exists());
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

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_cfg4c_adopt_release_detach_gate_and_source_coupled_freeze() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_fixture(repo);
    let svc = service();
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    init_and_anchor(&svc, repo).await;
    let base_before_adopt = git_stdout(repo, &["rev-parse", "HEAD"]).trim().to_string();

    // 1. Adopt claim on a hand literal at priority 100.
    let adopt_path = OptionPath::new(vec!["optAdopt".into()]).unwrap();
    let adopt = propose_config::execute(
        &svc,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![ProposeChange::Adopt {
                path: adopt_path.clone(),
                scope: nod_domain::config_intent::IntentScope::new(vec![
                    "alpha".into(),
                    "beta".into(),
                ]),
            }],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "e2e adopt".into(),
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
        adopt.outcome,
        ProposeOutcome::Kept,
        "adopt gate: {:?}",
        adopt.gate
    );
    assert!(adopt.gate.satisfied, "{:?}", adopt.gate.blocking);
    assert_eq!(adopt.changes.len(), 1);
    let adopt_id: IntentId = adopt.changes[0].id.clone();
    assert_eq!(adopt.changes[0].op, "set");
    let intent_file = repo.join(format!("nod/intents/{}.json", adopt_id.as_str()));
    assert!(intent_file.is_file());
    let raw_intent = std::fs::read_to_string(&intent_file).unwrap();
    assert!(raw_intent.contains("\"schema_version\": 1"), "{raw_intent}");
    let adopt_commit = commit_config::execute(
        &svc,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: Some(adopt.proposal_digest.as_str().to_string()),
            branch: None,
            message: Some("e2e adopt".into()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    let adopt_message = git_stdout(repo, &["show", "-s", "--format=%B", &adopt_commit.commit]);
    assert!(
        adopt_message.contains("Nod-Operation: adopt"),
        "{adopt_message}"
    );
    assert!(git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());

    // 2. config_gate proves the adopt commit deterministically.
    let gate = gate_config::execute(
        &svc,
        GateRequest {
            repo: repo.to_path_buf(),
            base: base_before_adopt.clone(),
            revision: Some(adopt_commit.commit.clone()),
            accept_cross_system: Vec::new(),
            accept_drift: false,
            actor: "user:e2e".into(),
            inventory: None,
        },
    )
    .await
    .unwrap();
    assert!(
        gate.decision.satisfied,
        "gate blocking: {:?}",
        gate.decision.blocking
    );
    assert!(gate.recorded);
    assert!(gate.gate_digest.is_some());
    assert_eq!(gate.changed_ids, vec![adopt_id.as_str().to_string()]);
    let gate_again = gate_config::execute(
        &svc,
        GateRequest {
            repo: repo.to_path_buf(),
            base: base_before_adopt,
            revision: Some(adopt_commit.commit.clone()),
            accept_cross_system: Vec::new(),
            accept_drift: false,
            actor: "user:other".into(),
            inventory: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(gate.gate_digest, gate_again.gate_digest);

    // 3. Release through a verified patch deleting the hand literal.
    let hand_path = repo.join("lib/options.nix");
    let original_hand = std::fs::read(&hand_path).unwrap();
    let released = String::from_utf8(original_hand.clone()).unwrap();
    let released = released.replace("  config.optAdopt = \"hand-value\";\n", "");
    assert_ne!(released.as_bytes(), original_hand.as_slice());
    std::fs::write(&hand_path, released.as_bytes()).unwrap();
    let release_patch = git_diff(repo, "lib/options.nix");
    git(repo, &["checkout", "--", "lib/options.nix"]);
    assert_eq!(std::fs::read(&hand_path).unwrap(), original_hand);
    let release = handover_config::execute(
        &svc,
        HandoverRequest {
            repo: repo.to_path_buf(),
            kind: HandoverKind::Release,
            intents: vec![adopt_id.clone()],
            patch: Some(release_patch),
            reason: "e2e release".into(),
            dry_run: false,
            actor: "user:e2e".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        release.outcome,
        ProposeOutcome::Kept,
        "release gate: {:?}",
        release.gate
    );
    assert!(release.gate.satisfied, "{:?}", release.gate.blocking);
    assert!(release.patch_digest.is_some());
    assert!(release.evidence.recorded);
    let release_commit = commit_config::execute(
        &svc,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: release.proposal_digest.clone(),
            branch: None,
            message: Some("e2e release".into()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    let release_message = git_stdout(repo, &["show", "-s", "--format=%B", &release_commit.commit]);
    assert!(
        release_message.contains("Nod-Operation: release"),
        "{release_message}"
    );
    assert!(
        release_message.contains("Nod-Patch-Digest:"),
        "{release_message}"
    );
    // Undo of a patch-carrying commit is refused.
    let undo = propose_config::execute(
        &svc,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: Vec::new(),
            dry_run: false,
            surface: None,
            undo: Some(release_commit.commit.clone()),
            reason: "undo release".into(),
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
    assert_eq!(undo.body.code, "config.undo_unsupported");

    // 4. Detach through a verified patch adding the hand literal back,
    // deleting the intent in the same Q.
    let detach_content = String::from_utf8(original_hand.clone()).unwrap();
    std::fs::write(&hand_path, detach_content.as_bytes()).unwrap();
    let detach_patch = git_diff(repo, "lib/options.nix");
    git(repo, &["checkout", "--", "lib/options.nix"]);
    let detach = handover_config::execute(
        &svc,
        HandoverRequest {
            repo: repo.to_path_buf(),
            kind: HandoverKind::Detach,
            intents: vec![adopt_id.clone()],
            patch: Some(detach_patch),
            reason: "e2e detach".into(),
            dry_run: false,
            actor: "user:e2e".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        detach.outcome,
        ProposeOutcome::Kept,
        "detach gate: {:?}",
        detach.gate
    );
    assert!(detach.gate.satisfied, "{:?}", detach.gate.blocking);
    assert!(!intent_file.exists());
    let detach_commit = commit_config::execute(
        &svc,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: detach.proposal_digest.clone(),
            branch: None,
            message: Some("e2e detach".into()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    let detach_message = git_stdout(repo, &["show", "-s", "--format=%B", &detach_commit.commit]);
    assert!(
        detach_message.contains("Nod-Operation: detach"),
        "{detach_message}"
    );
    assert!(git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());
    // Plain nodless evaluation works and produces a drvPath.
    let alpha_drv = nix_eval_drv(repo, "alpha");
    assert!(alpha_drv.ends_with(".drv"), "{alpha_drv}");
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);

    // 5. Freeze on a source-coupled fixture passes via SourceCouplingOnly.
    let freeze_dir = tempfile::tempdir().unwrap();
    let freeze_repo = freeze_dir.path();
    write_fixture(freeze_repo);
    let freeze_service = service();
    init_and_anchor(&freeze_service, freeze_repo).await;
    let adopt_bool = propose_config::execute(
        &freeze_service,
        ProposeRequest {
            repo: freeze_repo.to_path_buf(),
            changes: vec![ProposeChange::Adopt {
                path: OptionPath::new(vec!["optAdopt".into()]).unwrap(),
                scope: nod_domain::config_intent::IntentScope::new(vec!["alpha".into()]),
            }],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "freeze source coupled".into(),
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
        adopt_bool.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        adopt_bool.gate
    );
    commit_config::execute(
        &freeze_service,
        CommitRequest {
            repo: freeze_repo.to_path_buf(),
            proposal_digest: Some(adopt_bool.proposal_digest.as_str().to_string()),
            branch: None,
            message: Some("adopt bool".into()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    let frozen = freeze_config::execute(
        &freeze_service,
        FreezeRequest {
            repo: freeze_repo.to_path_buf(),
            reason: "freeze source coupled".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        frozen.outcome,
        ProposeOutcome::Kept,
        "freeze gate: {:?}",
        frozen.gate
    );
    assert!(frozen.gate.satisfied, "{:?}", frozen.gate.blocking);
}
