//! Ignored real-Nix end-to-end flow for CFG-4b (spec §20): v1 loader upgrade
//! with equal drvPath, exclude-module with fallout+confirm, snapshot remove,
//! tag selector + refresh after inventory tag change, package add equal to
//! hand, commit, plain nodless nix eval, freeze and export equality.
//! Run with `--ignored --nocapture`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nod_application::config_layer::ConfigLayerService;
use nod_application::use_cases::commit_config::{self, CommitRequest};
use nod_application::use_cases::export_config::{self, ExportRequest};
use nod_application::use_cases::freeze_config::{self, FreezeRequest};
use nod_application::use_cases::init_config::{self, InitRequest};
use nod_application::use_cases::propose_config::{
    self, ProposeChange, ProposeRequest, RemoveChange,
};
use nod_domain::config_intent::{
    IntentDocument, IntentId, IntentOp, IntentScope, IntentValue, ModuleKind, ModuleRef,
    ProposeOutcome, Selector,
};
use nod_domain::config_layer::{EvalLimits, OptionPath, RedactionRules};
use nod_domain::config_workspace::InitOutcome;
use nod_domain::host::HostEntity;
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_infrastructure::config_layer::loader::{CANONICAL_LOADER_V1, CANONICAL_LOADER_V2};
use nod_infrastructure::config_layer::{
    GitEvidenceStore, GitIntentRepo, GitSourceFetch, InMemoryEvalCache, NixCliEvaluation,
    NixOsSurfaceAdapter,
};

const FLAKE_NIX: &str = r#"{
  description = "existing-repo v2 e2e fixture";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      pkgs = nixpkgs-unstable.legacyPackages.x86_64-linux;
      hosts = import ./hosts.nix;
      mkSystem = import ./lib/mk-system.nix;
      scanned = map (name: ./modules + "/${name}")
        (builtins.attrNames (builtins.readDir ./modules));
    in {
      nixosConfigurations = builtins.mapAttrs
        (name: host: mkSystem { inherit lib pkgs name host scanned; })
        hosts;
    };
}
"#;

const FLAKE_HAND: &str = r#"{
  description = "existing-repo v2 e2e hand fixture";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      pkgs = nixpkgs-unstable.legacyPackages.x86_64-linux;
      hosts = import ./hosts.nix;
      mkSystem = import ./lib/mk-system.nix;
    in {
      nixosConfigurations = builtins.mapAttrs
        (name: host: mkSystem { inherit lib pkgs name host; })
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
  options.optPackage = lib.mkOption { type = lib.types.nullOr lib.types.package; default = null; };
  options.optPkgList = lib.mkOption { type = lib.types.listOf lib.types.package; default = [ ]; };
  options.system.build.toplevel = lib.mkOption { type = lib.types.unspecified; };
  config.optScalar = lib.mkDefault "hand";
  config.optList = [ "base" "keep" ];
  config.system.build.toplevel = builtins.derivation {
    name = "existing-repo-v2-${name}";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "touch $out" ];
    summary = builtins.toJSON {
      inherit (config) optBool optScalar optList optAttrs;
      optPkg = if config.optPackage == null then null else config.optPackage.drvPath;
      optPkgList = map (pkg: pkg.drvPath) config.optPkgList;
    };
  };
}
"#;

const REMOVABLE_NIX: &str = r#"{ lib, ... }: {
  options.optRemoved = lib.mkOption { type = lib.types.bool; default = true; };
  config.optRemoved = true;
}
"#;

const BUILDER_ANCHORED: &str = r#"{ lib, pkgs, name, host, scanned }:
  lib.evalModules {
    specialArgs = { inherit name host; };
    modules = [
      ./options.nix
      (import ../nod/loader.nix { system = name; })
      ({ ... }: { config._module.args.pkgs = pkgs; })
    ] ++ scanned;
  }
"#;

const BUILDER_HAND: &str = r#"{ lib, pkgs, name, host }:
  lib.evalModules {
    specialArgs = { inherit name host; };
    modules = [
      ./options.nix
      ({ ... }: { config._module.args.pkgs = pkgs; })
      ./hand.nix
    ];
  }
"#;

const HAND_NIX: &str = r#"{ lib, pkgs, name, ... }: {
  config = {
    optBool = name == "alpha";
    optScalar = if name == "beta" then "intent" else "hand";
    optList = lib.mkForce [ "keep" ];
    optPkgList = [ pkgs.hello ];
  };
}
"#;

const V1_SET_OPTBOOL: &str = r#"{
  "actor": "user:fixture",
  "id": "set-optbool",
  "op": "set",
  "path": [
    "optBool"
  ],
  "reason": "existing repo fixture set bool",
  "schema_version": 1,
  "scope": {
    "systems": [
      "alpha"
    ]
  },
  "surface": "nixos",
  "value": {
    "data": true,
    "kind": "literal"
  }
}
"#;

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
    ConfigLayerService::new(
        Arc::new(GitSourceFetch::new("nod/intents")),
        vec![adapter],
        "nod/intents",
        limits,
    )
    .with_intent_repo(Arc::new(GitIntentRepo::new("nod/intents")))
    .with_evidence_store(Arc::new(GitEvidenceStore::new()))
    .with_redaction_rules(RedactionRules::default())
}

fn write_repo(repo: &Path) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(repo.join("flake.nix"), FLAKE_NIX).unwrap();
    std::fs::write(repo.join("hosts.nix"), HOSTS_NIX).unwrap();
    std::fs::create_dir_all(repo.join("lib")).unwrap();
    std::fs::create_dir_all(repo.join("modules")).unwrap();
    std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
    std::fs::write(repo.join("lib/options.nix"), OPTIONS_NIX).unwrap();
    std::fs::write(repo.join("lib/mk-system.nix"), BUILDER_ANCHORED).unwrap();
    std::fs::write(repo.join("modules/removable.nix"), REMOVABLE_NIX).unwrap();
    std::fs::write(repo.join("nod/loader.nix"), CANONICAL_LOADER_V1).unwrap();
    std::fs::write(repo.join("nod/intents/set-optbool.json"), V1_SET_OPTBOOL).unwrap();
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
            "nod",
            ".nod.toml",
        ],
    );
    git(repo, &["commit", "-qm", "initial v1 repo"]);
}

fn write_hand_repo(repo: &Path, hand: &Path) {
    std::fs::create_dir_all(hand.join("lib")).unwrap();
    std::fs::copy(repo.join("flake.lock"), hand.join("flake.lock")).unwrap();
    std::fs::write(hand.join("flake.nix"), FLAKE_HAND).unwrap();
    std::fs::write(hand.join("hosts.nix"), HOSTS_NIX).unwrap();
    std::fs::write(hand.join("lib/options.nix"), OPTIONS_NIX).unwrap();
    std::fs::write(hand.join("lib/mk-system.nix"), BUILDER_HAND).unwrap();
    std::fs::write(hand.join("lib/hand.nix"), HAND_NIX).unwrap();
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
            "--option",
            "allow-import-from-derivation",
            "false",
            &reference,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "nix eval failed for {system}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn hosts(alpha_tags: &[&str], beta_tags: &[&str]) -> Vec<HostEntity> {
    let mut alpha = HostEntity::new("alpha", "alpha", false);
    alpha.tags = alpha_tags.iter().map(|tag| tag.to_string()).collect();
    let mut beta = HostEntity::new("beta", "beta", false);
    beta.tags = beta_tags.iter().map(|tag| tag.to_string()).collect();
    vec![alpha, beta]
}

fn exclude_document() -> IntentDocument {
    IntentDocument {
        schema_version: 2,
        id: IntentId::parse("exclude-removable").unwrap(),
        surface: "nixos".into(),
        scope: IntentScope::new(vec!["alpha".into(), "beta".into()]),
        path: None,
        op: IntentOp::ExcludeModule,
        value: None,
        reason: "exclude removable feature module".into(),
        actor: "user:e2e".into(),
        order: None,
        provenance: None,
        module: Some(ModuleRef {
            kind: ModuleKind::RepoPath,
            path: "modules/removable.nix".into(),
        }),
        freeze: None,
    }
}

fn selector_document() -> IntentDocument {
    IntentDocument {
        schema_version: 2,
        id: IntentId::parse("set-selector").unwrap(),
        surface: "nixos".into(),
        scope: IntentScope::with_selector(Vec::new(), Selector::tag("edge")),
        path: Some(OptionPath::new(vec!["optScalar".into()]).unwrap()),
        op: IntentOp::Set,
        value: Some(IntentValue::literal(serde_json::json!("intent"))),
        reason: "selector set optScalar".into(),
        actor: "user:e2e".into(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    }
}

fn package_add_document() -> IntentDocument {
    IntentDocument {
        schema_version: 2,
        id: IntentId::parse("add-package").unwrap(),
        surface: "nixos".into(),
        scope: IntentScope::new(vec!["alpha".into(), "beta".into()]),
        path: Some(OptionPath::new(vec!["optPkgList".into()]).unwrap()),
        op: IntentOp::Add,
        value: Some(
            IntentValue::from_proposal_value(&serde_json::json!({
                "kind": "package",
                "data": [{"attr": ["hello"]}]
            }))
            .unwrap(),
        ),
        reason: "add package from pkgs".into(),
        actor: "user:e2e".into(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    }
}

async fn commit_proposal(service: &ConfigLayerService, repo: &Path, digest: &str, message: &str) {
    let commit = commit_config::execute(
        service,
        CommitRequest {
            repo: repo.to_path_buf(),
            proposal_digest: Some(digest.to_string()),
            branch: None,
            message: Some(message.to_string()),
            reprove: false,
            actor: "user:e2e".into(),

            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert!(commit.restored);
}

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_cfg4b_upgrade_exclude_snapshot_selector_package_freeze() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_repo(repo);
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    let before_alpha = nix_eval_drv(repo, "alpha");
    let before_beta = nix_eval_drv(repo, "beta");
    let service = service();

    // 1. Upgrade loader v1 -> v2 with equal drvPaths.
    let upgrade = init_config::execute(
        &service,
        InitRequest {
            repo: repo.to_path_buf(),
            verify: false,
            base: None,
            dry_run: false,
            upgrade: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(upgrade.outcome, InitOutcome::Kept, "{:?}", upgrade.gate);
    assert!(upgrade.gate.satisfied);
    assert_eq!(
        std::fs::read_to_string(repo.join("nod/loader.nix")).unwrap(),
        CANONICAL_LOADER_V2
    );
    assert_eq!(nix_eval_drv(repo, "alpha"), before_alpha);
    assert_eq!(nix_eval_drv(repo, "beta"), before_beta);
    git(repo, &["add", "nod/loader.nix"]);
    git(repo, &["commit", "-qm", "upgrade loader v2"]);

    // 2. Exclusion: unconfirmed fallout reverts; confirmed keeps and commits.
    let inventory = hosts(&["edge"], &["core"]);
    let unconfirmed = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![ProposeChange::Upsert {
                document: exclude_document(),
                freeze_ack: false,
            }],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "exclude removable module".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: Some(inventory.clone()),
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(unconfirmed.outcome, ProposeOutcome::Reverted);
    assert!(unconfirmed
        .gate
        .blocking
        .iter()
        .any(|failure| failure.code == "fallout_unconfirmed"));
    assert_eq!(unconfirmed.fallout.len(), 1);
    assert!(unconfirmed.fallout[0]
        .removed_options
        .iter()
        .any(|path| path.segments() == ["optRemoved"]));

    let excluded = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![ProposeChange::Upsert {
                document: exclude_document(),
                freeze_ack: false,
            }],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "exclude removable module".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: Some(inventory.clone()),
            confirm_fallout: true,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        excluded.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        excluded.gate
    );
    assert!(excluded.evidence.recorded);
    commit_proposal(
        &service,
        repo,
        excluded.proposal_digest.as_str(),
        "exclude removable module",
    )
    .await;

    // 3. Snapshot remove, selector and package add in one proposal.
    let changes = vec![
        ProposeChange::Remove(RemoveChange {
            path: OptionPath::new(vec!["optList".into()]).unwrap(),
            scope: IntentScope::new(vec!["alpha".into(), "beta".into()]),
            elements: Some(vec![serde_json::json!("base")]),
            keys: None,
            id: Some(IntentId::parse("override-optlist").unwrap()),
        }),
        ProposeChange::Upsert {
            document: selector_document(),
            freeze_ack: false,
        },
        ProposeChange::Upsert {
            document: package_add_document(),
            freeze_ack: false,
        },
    ];
    let combined = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes,
            dry_run: false,
            surface: None,
            undo: None,
            reason: "snapshot selector package".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: Some(inventory),
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        combined.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        combined.gate
    );
    assert!(combined.gate.satisfied);
    assert_eq!(combined.selector_resolutions.len(), 1);
    assert_eq!(combined.selector_resolutions[0].systems, vec!["alpha"]);
    commit_proposal(
        &service,
        repo,
        combined.proposal_digest.as_str(),
        "snapshot selector package",
    )
    .await;

    // Remove/override on package lists is refused (deferred C20).
    let package_remove = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![ProposeChange::Remove(RemoveChange {
                path: OptionPath::new(vec!["optPkgList".into()]).unwrap(),
                scope: IntentScope::new(vec!["alpha".into(), "beta".into()]),
                elements: Some(vec![serde_json::json!("x")]),
                keys: None,
                id: None,
            })],
            dry_run: false,
            surface: None,
            undo: None,
            reason: "remove package list".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: Some(hosts(&[], &["edge"])),
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(package_remove.body.code, "config.value_kind_unsupported");
    assert_eq!(package_remove.exit_code(), 3);

    // 4. Refresh selector after inventory tag change (tag moves to beta).
    let refreshed = propose_config::execute(
        &service,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: Vec::new(),
            dry_run: false,
            surface: None,
            undo: None,
            reason: "tag moved to beta".into(),
            actor: "user:e2e".into(),
            refresh: vec![IntentId::parse("set-selector").unwrap()],
            inventory: Some(hosts(&[], &["edge"])),
            confirm_fallout: false,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        refreshed.outcome,
        ProposeOutcome::Kept,
        "{:?}",
        refreshed.gate
    );
    assert_eq!(refreshed.selector_resolutions.len(), 1);
    assert_eq!(refreshed.selector_resolutions[0].systems, vec!["beta"]);
    commit_proposal(
        &service,
        repo,
        refreshed.proposal_digest.as_str(),
        "refresh selector tag",
    )
    .await;

    // 5. Plain nodless nix eval equals the hand-written equivalent.
    let hand_dir = tempfile::tempdir().unwrap();
    let hand = hand_dir.path();
    write_hand_repo(repo, hand);
    for system in ["alpha", "beta"] {
        assert_eq!(
            nix_eval_drv(repo, system),
            nix_eval_drv(hand, system),
            "drvPath mismatch vs hand for {system}"
        );
    }

    // 6. Export equality, freeze, post-freeze drvPath equality and unchanged lock.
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
            reason: "freeze v2 intents".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(freeze.outcome, ProposeOutcome::Kept, "{:?}", freeze.gate);
    assert!(freeze.gate.satisfied, "{:?}", freeze.gate.blocking);
    assert_eq!(nix_eval_drv(repo, "alpha"), nix_eval_drv(hand, "alpha"));
    assert_eq!(nix_eval_drv(repo, "beta"), nix_eval_drv(hand, "beta"));
    let loader_after = std::fs::read_to_string(repo.join("nod/loader.nix")).unwrap();
    assert_eq!(loader_after, export.nix);
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);
}
