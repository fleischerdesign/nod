//! Ignored real-Nix end-to-end flow for CFG-4d: repo-own option preference,
//! in-scope brings via definition index + batched values, and opt-in
//! counterfactual comparison on a synthetic repo feature fixture.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use nod_application::config_layer::ConfigLayerService;
use nod_application::use_cases::init_config::{self, InitRequest};
use nod_application::use_cases::propose_config::{self, ProposeChange, ProposeRequest};
use nod_domain::config_brings::{
    AlternativeComparisonResult, BringsAttribution, BringsResult, RepoAlternativeBasis,
};
use nod_domain::config_intent::{
    derive_id_v2, IntentDocument, IntentOp, IntentScope, IntentValue, ProposeOutcome,
};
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

const FLAKE_NIX: &str = r#"{
  description = "cfg4d e2e repo-feature fixture";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      hosts = import ./hosts.nix;
      mkSystem = import ./lib/mk-system.nix;
    in {
      nixosConfigurations = builtins.mapAttrs
        (name: host: mkSystem { inherit lib name host self; })
        hosts;
    };
}
"#;

const HOSTS_NIX: &str = r#"{
  agg = { feature = false; };
  ref = { feature = true; };
  target = { feature = false; };
}
"#;

const BASE_NIX: &str = r#"{ lib, name, host, config, ... }: {
  options.system.build.toplevel = lib.mkOption { type = lib.types.unspecified; };
  config = lib.mkMerge [
    {
      system.build.toplevel = builtins.derivation {
        name = "cfg4d-${name}";
        system = "x86_64-linux";
        builder = "/bin/sh";
        args = [ "-c" "touch $out" ];
        summary = builtins.toJSON {
          host = name;
          feature = config.feature.enable;
          upstream = config.upstream.enable;
          backup = config.upstream.backup;
          contract = config.upstream.contract;
        };
      };
    }
    (lib.mkIf host.feature { feature.enable = true; })
  ];
}
"#;

const UPSTREAM_NIX: &str = r#"{ lib, ... }: {
  options.upstream.enable = lib.mkOption { type = lib.types.bool; default = false; };
  options.upstream.backup = lib.mkOption { type = lib.types.bool; default = false; };
  options.upstream.contract = lib.mkOption { type = lib.types.bool; default = false; };
}
"#;

const FEATURE_NIX: &str = r#"{ lib, config, ... }: {
  options.feature.enable = lib.mkOption { type = lib.types.bool; default = false; };
  config = lib.mkIf config.feature.enable {
    upstream.enable = true;
    upstream.backup = true;
    upstream.contract = true;
  };
}
"#;

const MK_UNANCHORED: &str = r#"{ lib, name, host, self }:
lib.evalModules {
  specialArgs = { inherit name host self; };
  modules = [
    ./base.nix
    ../modules/feature.nix
    (builtins.path { path = ../vendor/upstream.nix; name = "upstream.nix"; })
  ];
}
"#;

const MK_ANCHORED: &str = r#"{ lib, name, host, self }:
lib.evalModules {
  specialArgs = { inherit name host self; };
  modules = [
    ./base.nix
    ../modules/feature.nix
    (builtins.path { path = ../vendor/upstream.nix; name = "upstream.nix"; })
    (import ../nod/loader.nix { system = name; })
  ];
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
    std::fs::write(repo.join("lib/base.nix"), BASE_NIX).unwrap();
    std::fs::write(repo.join("lib/mk-system.nix"), MK_UNANCHORED).unwrap();
    std::fs::create_dir_all(repo.join("modules")).unwrap();
    std::fs::write(repo.join("modules/feature.nix"), FEATURE_NIX).unwrap();
    std::fs::create_dir_all(repo.join("vendor")).unwrap();
    std::fs::write(repo.join("vendor/upstream.nix"), UPSTREAM_NIX).unwrap();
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
            "vendor",
            ".nod.toml",
        ],
    );
    git(repo, &["commit", "-qm", "initial cfg4d fixture"]);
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

fn path(segments: &[&str]) -> OptionPath {
    OptionPath::new(segments.iter().map(|segment| segment.to_string())).unwrap()
}

fn set_document(id: &str, path: &OptionPath, value: bool, system: &str) -> IntentDocument {
    let scope = IntentScope::new(vec![system.to_string()]);
    let scope = if id.is_empty() {
        scope
    } else {
        IntentScope::new(vec![system.to_string()])
    };
    let _ = scope;
    let id_value = nod_domain::config_intent::IntentId::parse(id).unwrap();
    IntentDocument {
        schema_version: 1,
        id: id_value,
        surface: "nixos".to_string(),
        scope: IntentScope::new(vec![system.to_string()]),
        path: Some(path.clone()),
        op: IntentOp::Set,
        value: Some(IntentValue::literal(serde_json::json!(value))),
        reason: "e2e cfg4d".to_string(),
        actor: "user:e2e".to_string(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    }
}

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_cfg4d_preference_brings_and_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_fixture(repo);
    let svc = service();
    init_and_anchor(&svc, repo).await;
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    let started = Instant::now();

    // 1. Intent on the upstream option path: preference finding +
    //    counterfactual comparison bypassing backup/contract options.
    let upstream = path(&["upstream", "enable"]);
    let upstream_id = derive_id_v2(
        IntentOp::Set,
        Some(&upstream),
        None,
        &IntentScope::new(vec!["target".to_string()]),
    );
    let upstream_report = propose_config::execute(
        &svc,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![ProposeChange::Upsert {
                document: set_document(upstream_id.as_str(), &upstream, true, "target"),
                freeze_ack: false,
            }],
            dry_run: true,
            surface: None,
            undo: None,
            reason: "e2e upstream option".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: true,
            compare_alternatives: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        upstream_report.outcome,
        ProposeOutcome::DryRun,
        "{:?}",
        upstream_report.gate
    );
    assert!(
        upstream_report.gate.satisfied,
        "{:?}",
        upstream_report.gate.blocking
    );
    let brings = upstream_report
        .check
        .brings
        .as_ref()
        .expect("brings report");
    assert_eq!(brings.result, BringsResult::Proven, "{brings:?}");
    let target_brings = brings
        .systems
        .iter()
        .find(|system| system.system == "target")
        .expect("target brings");
    assert_eq!(target_brings.result, BringsResult::Proven);
    let target_diff = target_brings.option_diff.as_ref().expect("option diff");
    assert!(target_diff
        .added
        .iter()
        .chain(target_diff.modified.iter())
        .any(|entry| entry.path == upstream && entry.attribution == BringsAttribution::Direct));

    let finding = upstream_report
        .preference
        .iter()
        .find(|finding| finding.target_path == upstream)
        .expect("preference finding");
    assert_eq!(finding.basis, RepoAlternativeBasis::SameFileDeclaration);
    assert!(finding.reference_systems.contains(&"ref".to_string()));
    assert!(finding
        .reference_files
        .contains(&"modules/feature.nix".to_string()));
    let candidate = finding
        .candidates
        .iter()
        .find(|candidate| candidate.path == path(&["feature", "enable"]))
        .expect("feature.enable candidate");
    assert_eq!(candidate.value_on_reference, serde_json::json!(true));
    assert_eq!(candidate.value_on_target, serde_json::json!(false));
    let comparison = finding.comparison.as_ref().expect("comparison");
    assert!(comparison.verified, "{comparison:?}");
    assert_eq!(
        comparison.result,
        AlternativeComparisonResult::Verified,
        "{comparison:?}"
    );
    assert_eq!(comparison.method, "rendered_extension");
    assert!(comparison
        .limitations
        .contains(&"alternative_out_of_scope_not_evaluated".to_string()));
    let bypassed: Vec<String> = comparison
        .bypassed
        .iter()
        .map(OptionPath::display_dotted)
        .collect();
    assert!(
        bypassed.contains(&"upstream.backup".to_string()),
        "bypassed: {bypassed:?}"
    );
    assert!(
        bypassed.contains(&"upstream.contract".to_string()),
        "bypassed: {bypassed:?}"
    );
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);

    // 2. Intent on the repo-own option: brings list the upstream options
    //    attributed repo/external, and no preference finding is emitted.
    let repo_option = path(&["feature", "enable"]);
    let repo_id = derive_id_v2(
        IntentOp::Set,
        Some(&repo_option),
        None,
        &IntentScope::new(vec!["target".to_string()]),
    );
    let repo_report = propose_config::execute(
        &svc,
        ProposeRequest {
            repo: repo.to_path_buf(),
            changes: vec![ProposeChange::Upsert {
                document: set_document(repo_id.as_str(), &repo_option, true, "target"),
                freeze_ack: false,
            }],
            dry_run: true,
            surface: None,
            undo: None,
            reason: "e2e repo option".into(),
            actor: "user:e2e".into(),
            refresh: Vec::new(),
            inventory: None,
            confirm_fallout: false,
            brings: true,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(repo_report.outcome, ProposeOutcome::DryRun);
    assert!(
        repo_report.preference.is_empty(),
        "{:?}",
        repo_report.preference
    );
    let repo_brings = repo_report.check.brings.as_ref().expect("brings report");
    assert_eq!(repo_brings.result, BringsResult::Proven);
    let repo_diff = repo_brings
        .systems
        .iter()
        .find(|system| system.system == "target")
        .and_then(|system| system.option_diff.as_ref())
        .expect("option diff");
    let listed: Vec<(String, BringsAttribution)> = repo_diff
        .added
        .iter()
        .chain(repo_diff.modified.iter())
        .map(|entry| (entry.path.display_dotted(), entry.attribution))
        .collect();
    assert!(
        listed.iter().any(|(path, attribution)| {
            path == "upstream.backup"
                && matches!(
                    attribution,
                    BringsAttribution::Repo | BringsAttribution::External
                )
        }),
        "listed: {listed:?}"
    );
    assert!(
        listed.iter().any(|(path, attribution)| {
            path == "upstream.contract"
                && matches!(
                    attribution,
                    BringsAttribution::Repo | BringsAttribution::External
                )
        }),
        "listed: {listed:?}"
    );
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);
    let elapsed = started.elapsed().as_secs_f64();
    println!("cfg4d e2e elapsed: {elapsed:.2} s");
    assert!(elapsed < 120.0, "cfg4d e2e exceeded 120 s: {elapsed:.2}");
}
