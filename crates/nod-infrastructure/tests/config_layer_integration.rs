//! CFG-2 infrastructure contract tests (fake Nix CLI) and bounded real-Nix
//! fixture tests (ignored by default).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nod_application::use_cases::check_config::CheckRequest;
use nod_domain::config_layer::{
    reason, CheckDepth, DefinitionOwner, EvalEnvironment, EvalLimits, EvalRequest, Observation,
    OptionPath, RedactionRules, SourceState, SurfaceQuery, ValuePath, ValueRepr,
};
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::ports::config_layer::{EvaluationPort, SurfaceAdapterPort};
use nod_infrastructure::config_layer::{
    GitSourceFetch, InMemoryEvalCache, NixCliEvaluation, NixOsSurfaceAdapter,
};
use serde_json::Value;

fn write_script(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-nix");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
}

fn source_state(path: &Path, revision: &str) -> SourceState {
    SourceState {
        snapshot: SourceSnapshot {
            revision: revision.to_string(),
            source_path: path.to_path_buf(),
            digest: Some("sha256-test".to_string()),
            pinned: false,
        },
        dirty: false,
        untracked_count: 0,
        untracked_included: false,
        tree: Some("tree-test".to_string()),
    }
}

fn request(source: &SourceState, query: SurfaceQuery, raw: bool) -> EvalRequest {
    EvalRequest {
        source: source.clone(),
        surface_id: "nixos".to_string(),
        system: Some(nod_domain::config_layer::SystemRef {
            surface_id: "nixos".to_string(),
            name: "alpha".to_string(),
            closure_attr: "nixosConfigurations.alpha.config.system.build.toplevel".to_string(),
        }),
        query,
        env: EvalEnvironment::default(),
        raw,
        base_view: false,
    }
}

fn eval_script(dir: &Path, response: &str) -> String {
    format!(
        r#"LOG="{log}"
printf '%s\n' "$*" >> "$LOG"
if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "flake" ] && [ "$2" = "metadata" ]; then
  printf '{{}}\n'
elif [ "$1" = "flake" ] && [ "$2" = "show" ]; then
  printf '%s\n' '{{"nixosConfigurations":{{"alpha":{{"type":"nixos-configuration"}}}},"homeConfigurations":{{"u":{{"type":"home-manager-configuration"}}}}}}'
elif [ "$1" = "eval" ]; then
  cat <<'NIX_JSON'
{response}
NIX_JSON
else
  echo "unexpected fake nix invocation: $*" >&2
  exit 2
fi"#,
        log = dir.join("args.log").display()
    )
}

#[tokio::test]
async fn fake_nix_option_query_parses_redacts_and_passes_read_only_flags() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(
        source_path.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root"}"#,
    )
    .unwrap();
    let response = r#"{
  "present": true,
  "descriptor": {"typeName":"bool","structured":true,"readOnly":false,"description":"desc","valuePathsAllowed":false},
  "value": {"kind":"json","json":"\"password=hunter2\"","reason":null},
  "defined": true,
  "valueExists": true,
  "definitions": [
    {"file":"nod/intents/one.json","priority":100,"value":{"kind":"json","json":"true","reason":null}}
  ],
  "originAvailable": true,
  "effectivePriority": null
}"#;
    let script = write_script(dir.path(), &eval_script(dir.path(), response));
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::new(vec!["secrets/*.age".into()])),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let path: OptionPath = OptionPath::new(vec!["services".into(), "foo".into()]).unwrap();
    let observation = evaluation
        .execute(request(
            &source,
            SurfaceQuery::Option {
                path,
                include_descriptor: true,
                include_definitions: true,
            },
            true,
        ))
        .await
        .unwrap();
    let Observation::Option {
        descriptor,
        observation,
        raw,
    } = observation
    else {
        panic!("expected option observation");
    };
    let descriptor = descriptor.unwrap();
    assert_eq!(descriptor.type_name, "bool");
    assert_eq!(descriptor.description.as_deref(), Some("desc"));
    assert_eq!(
        observation.value,
        ValueRepr::Redacted {
            reason: Some("secret_pattern".into())
        }
    );
    assert_eq!(observation.definitions.len(), 1);
    assert_eq!(observation.definitions[0].owner, DefinitionOwner::Nod);
    assert_eq!(
        observation.definitions[0].strength,
        nod_domain::config_layer::Strength::Normal
    );
    assert!(observation.origin_status.available);
    let raw = raw.unwrap();
    assert!(raw.redacted);
    assert!(!raw.truncated);
    assert!(!raw.text.contains("hunter2"));
    assert!(raw.text.contains("[REDACTED]"));
    let args = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
    assert!(args.contains("--no-update-lock-file"));
    assert!(args.contains("--no-write-lock-file"));
    assert!(args.contains("--option allow-import-from-derivation false"));
    assert!(!args.contains("--impure"));
    assert!(!args.contains("--accept-flake-config"));
}

#[tokio::test]
async fn fake_nix_discovery_marker_inventory_and_value() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    let script = write_script(
        dir.path(),
        &eval_script(dir.path(), r#"{"present":true,"valid":true,"ids":["one"]}"#),
    );
    let evaluation = Arc::new(
        NixCliEvaluation::new(
            EvalLimits::default(),
            Some(RedactionRules::default()),
            "nod/intents",
        )
        .with_binary(script.display().to_string()),
    );
    let adapter =
        NixOsSurfaceAdapter::new(evaluation.clone()).with_cache(Arc::new(InMemoryEvalCache::new()));
    let source = source_state(&source_path, "cand");
    let env = adapter.eval_environment(&source).await.unwrap();
    assert_eq!(env.flavour, "lix");
    assert_eq!(env.version, "2.95.4");
    assert!(env.pure);
    assert!(!env.impure);
    assert!(!env.ifd_allowed);
    assert!(!env.flake_config_accepted);
    let systems = adapter.discover_systems(&source, &env).await.unwrap();
    assert_eq!(systems.len(), 1);
    assert_eq!(systems[0].name, "alpha");
    assert_eq!(adapter.surface_id(), "nixos");
    assert!(adapter.capabilities().base_view);
    assert!(adapter.capabilities().structural_marker);
    assert!(adapter
        .unsupported_surfaces()
        .contains(&"homeConfigurations".to_string()));
    let marker = adapter
        .query(&source, &systems[0], &SurfaceQuery::Marker, &env, false)
        .await
        .unwrap();
    match marker {
        Observation::Marker(marker) => {
            assert!(marker.present);
            assert_eq!(marker.ids, vec!["one".to_string()]);
        }
        _ => panic!("expected marker"),
    }

    // Invalid marker shape is an invalid result.
    let dir2 = tempfile::tempdir().unwrap();
    let source_path2 = dir2.path().join("source");
    std::fs::create_dir_all(&source_path2).unwrap();
    let script2 = write_script(
        dir2.path(),
        &eval_script(dir2.path(), r#"{"present":true,"valid":false,"ids":[]}"#),
    );
    let evaluation2 = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script2.display().to_string());
    let source2 = source_state(&source_path2, "cand");
    let system = systems[0].clone();
    let error = evaluation2
        .execute(request(&source2, SurfaceQuery::Marker, false))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::ConfigLayer { ref code, .. } if code == "config.invalid_result"
    ));
    let _ = system;

    // Inventory and value parsing.
    let dir3 = tempfile::tempdir().unwrap();
    let source_path3 = dir3.path().join("source");
    std::fs::create_dir_all(&source_path3).unwrap();
    let inventory_response = r#"[
      {"path":["services","b"],"descriptor":{"typeName":"bool","structured":true,"readOnly":false,"description":null,"valuePathsAllowed":false}},
      {"path":["services","a"],"descriptor":{"typeName":"int","structured":true,"readOnly":false,"description":null,"valuePathsAllowed":false}}
    ]"#;
    let script3 = write_script(dir3.path(), &eval_script(dir3.path(), inventory_response));
    let evaluation3 = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script3.display().to_string());
    let source3 = source_state(&source_path3, "cand");
    let inventory = evaluation3
        .execute(request(
            &source3,
            SurfaceQuery::OptionInventory {
                under: None,
                include_values: false,
            },
            false,
        ))
        .await
        .unwrap();
    match inventory {
        Observation::Inventory {
            paths, descriptors, ..
        } => {
            assert_eq!(
                paths[0].segments(),
                &["services".to_string(), "a".to_string()]
            );
            assert_eq!(
                paths[1].segments(),
                &["services".to_string(), "b".to_string()]
            );
            assert_eq!(descriptors.len(), 2);
            assert_eq!(descriptors[0].type_name, "int");
        }
        _ => panic!("expected inventory"),
    }

    let value_response = r#"{
      "present": true,
      "descriptor": {"typeName":"attrsOf","structured":true,"readOnly":false,"description":null,"valuePathsAllowed":true},
      "value": {"kind":"json","json":"1","reason":null},
      "defined": true,
      "valueExists": true,
      "definitions": [],
      "originAvailable": true,
      "effectivePriority": null
    }"#;
    let dir4 = tempfile::tempdir().unwrap();
    let source_path4 = dir4.path().join("source");
    std::fs::create_dir_all(&source_path4).unwrap();
    let script4 = write_script(dir4.path(), &eval_script(dir4.path(), value_response));
    let evaluation4 = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script4.display().to_string());
    let source4 = source_state(&source_path4, "cand");
    let value_path = ValuePath::new(
        OptionPath::new(vec!["services".into(), "foo".into()]).unwrap(),
        vec!["a".into(), "b".into()],
    )
    .unwrap();
    let value = evaluation4
        .execute(request(
            &source4,
            SurfaceQuery::Value {
                path: value_path,
                include_definitions: true,
            },
            false,
        ))
        .await
        .unwrap();
    match value {
        Observation::Value { observation, .. } => {
            assert!(observation.defined);
            assert_eq!(observation.value, ValueRepr::json(serde_json::json!(1)));
        }
        _ => panic!("expected value observation"),
    }
}

#[tokio::test]
async fn fake_nix_timeout_failure_and_lock_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    let script = write_script(
        dir.path(),
        "case \"$*\" in *\"--version\"*) echo 'nix (Lix, like Nix) 2.95.4';; *\"flake metadata\"*) echo '{}';; *) sleep 3;; esac",
    );
    let limits = EvalLimits {
        query_timeout_secs: 1,
        ..Default::default()
    };
    let evaluation = NixCliEvaluation::new(limits, Some(RedactionRules::default()), "nod/intents")
        .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let error = evaluation
        .execute(request(&source, SurfaceQuery::Marker, false))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::ConfigLayer { ref code, .. } if code == "config.evaluation_timeout"
    ));

    // Nonzero evaluation failure redacts stderr and never puts it in code.
    let dir2 = tempfile::tempdir().unwrap();
    let source_path2 = dir2.path().join("source");
    std::fs::create_dir_all(&source_path2).unwrap();
    let script2 = write_script(
        dir2.path(),
        "case \"$*\" in *\"--version\"*) echo 'nix (Lix, like Nix) 2.95.4';; *\"flake metadata\"*) echo '{}';; *) echo 'password=hunter2' >&2; exit 1;; esac",
    );
    let evaluation2 = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script2.display().to_string());
    let source2 = source_state(&source_path2, "cand");
    let error = evaluation2
        .execute(request(&source2, SurfaceQuery::Marker, false))
        .await
        .unwrap_err();
    match error {
        NodError::ConfigLayer { code, detail } => {
            assert_eq!(code, "config.evaluation_failed");
            assert!(!detail.contains("hunter2"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Invalid flake.lock fails read-only preflight without spawning Nix.
    let dir3 = tempfile::tempdir().unwrap();
    let source_path3 = dir3.path().join("source");
    std::fs::create_dir_all(&source_path3).unwrap();
    std::fs::write(source_path3.join("flake.lock"), "not json").unwrap();
    let script3 = write_script(
        dir3.path(),
        &format!(
            "echo invoked >> {}",
            dir3.path().join("invoked.log").display()
        ),
    );
    let evaluation3 = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script3.display().to_string());
    let source3 = source_state(&source_path3, "cand");
    let error = evaluation3
        .probe_environment(&request(&source3, SurfaceQuery::Marker, false))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::ConfigLayer { ref code, .. } if code == "config.lock_unusable"
    ));
    assert!(!dir3.path().join("invoked.log").exists());

    // Missing redactor fails closed for values and raw output.
    let dir4 = tempfile::tempdir().unwrap();
    let source_path4 = dir4.path().join("source");
    std::fs::create_dir_all(&source_path4).unwrap();
    let script4 = write_script(
        dir4.path(),
        &eval_script(
            dir4.path(),
            r#"{"present":true,"descriptor":{"typeName":"bool","structured":true,"readOnly":false,"description":null,"valuePathsAllowed":false},"value":{"kind":"json","json":"true","reason":null},"defined":true,"valueExists":true,"definitions":[],"originAvailable":true,"effectivePriority":null}"#,
        ),
    );
    let evaluation4 = NixCliEvaluation::new(EvalLimits::default(), None, "nod/intents")
        .with_binary(script4.display().to_string());
    let source4 = source_state(&source_path4, "cand");
    let path = OptionPath::new(vec!["a".into()]).unwrap();
    let observation = evaluation4
        .execute(request(
            &source4,
            SurfaceQuery::Option {
                path,
                include_descriptor: false,
                include_definitions: false,
            },
            true,
        ))
        .await
        .unwrap();
    match observation {
        Observation::Option {
            observation, raw, ..
        } => {
            assert_eq!(
                observation.value,
                ValueRepr::unavailable(reason::REDACTION_UNAVAILABLE)
            );
            let raw = raw.unwrap();
            assert_eq!(
                raw.omitted_reason.as_deref(),
                Some(reason::REDACTION_UNAVAILABLE)
            );
            assert!(raw.text.is_empty());
        }
        _ => panic!("expected option"),
    }
}

fn git(repo: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

const FLAKE_TEMPLATE: &str = r#"{
  outputs = { self }: {
    nixosConfigurations = {
      alpha = {
        config = { services = { foo = { enable = VALUE_TOKEN; }; }; };
        options = { services = { foo = { enable = {
          _type = "option";
          type = { name = "bool"; };
          declarations = [ "hand.nix" ];
          definitions = [ { file = "hand.nix"; value = VALUE_TOKEN; } ];
          definitionsWithLocations = [ { file = "hand.nix"; value = VALUE_TOKEN; } ];
          description = "Foo enabled";
          readOnly = false;
        }; }; }; };
      };
      beta = {
        config = { services = { foo = { enable = true; }; }; };
        options = { services = { foo = { enable = {
          _type = "option";
          type = { name = "bool"; };
          declarations = [ "hand.nix" ];
          definitions = [ { file = "hand.nix"; value = true; } ];
          definitionsWithLocations = [ { file = "hand.nix"; value = true; } ];
          description = "Foo enabled";
          readOnly = false;
        }; }; }; };
      };
    };
  };
}
"#;

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_config_check_and_explain_paired_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    let flake = FLAKE_TEMPLATE.replace("VALUE_TOKEN", "true");
    std::fs::write(repo.join("flake.nix"), &flake).unwrap();
    std::fs::write(repo.join(".nod.toml"), "[config_layer]\nenabled = true\n").unwrap();
    git(repo, &["add", "flake.nix", ".nod.toml"]);
    git(repo, &["commit", "-qm", "init"]);
    let lock_before = std::fs::read(repo.join("flake.lock")).ok();

    let dirty = FLAKE_TEMPLATE.replace("VALUE_TOKEN", "false");
    std::fs::write(repo.join("flake.nix"), &dirty).unwrap();
    std::fs::write(repo.join("untracked.txt"), "ignored").unwrap();

    let limits = EvalLimits::default();
    let evaluation = Arc::new(NixCliEvaluation::new(
        limits.clone(),
        Some(RedactionRules::default()),
        "nod/intents",
    ));
    let adapter: Arc<dyn SurfaceAdapterPort> = Arc::new(
        NixOsSurfaceAdapter::new(evaluation.clone()).with_cache(Arc::new(InMemoryEvalCache::new())),
    );
    let source_fetch = Arc::new(GitSourceFetch::new("nod/intents"));
    let service = nod_application::config_layer::ConfigLayerService::new(
        source_fetch,
        vec![adapter],
        "nod/intents",
        limits,
    );
    let report = nod_application::use_cases::check_config::execute(
        &service,
        nod_application::use_cases::check_config::CheckRequest {
            repo: repo.to_path_buf(),
            base: Some("HEAD".to_string()),
            surface: None,
            system: None,
            paths: vec![
                OptionPath::new(vec!["services".into(), "foo".into(), "enable".into()]).unwrap(),
            ],
            raw: false,
            depth: nod_domain::config_layer::CheckDepth::Interactive,
            base_source: None,
            scope_systems: None,
            inventory: None,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, nod_domain::config_layer::CheckStatus::Proven);
    assert!(report.candidate.dirty);
    assert_eq!(report.candidate.untracked.count, 1);
    assert!(!report.candidate.untracked.included);
    let alpha = report
        .systems
        .iter()
        .find(|system| system.system.name == "alpha")
        .unwrap();
    assert_eq!(alpha.changes.len(), 1);
    assert_eq!(
        alpha.changes[0].state,
        nod_domain::config_layer::DerivedState::EffectiveSole
    );
    assert_eq!(
        alpha.changes[0].change,
        nod_domain::config_layer::ChangeKind::Modified
    );
    assert_eq!(
        alpha.changes[0].candidate.as_ref().unwrap().value,
        ValueRepr::json(serde_json::json!(false))
    );
    assert_eq!(
        alpha.changes[0].base.as_ref().unwrap().value,
        ValueRepr::json(serde_json::json!(true))
    );

    let inventory_report = nod_application::use_cases::check_config::execute(
        &service,
        nod_application::use_cases::check_config::CheckRequest {
            repo: repo.to_path_buf(),
            base: Some("HEAD".to_string()),
            surface: None,
            system: None,
            paths: Vec::new(),
            raw: false,
            depth: nod_domain::config_layer::CheckDepth::Interactive,
            base_source: None,
            scope_systems: None,
            inventory: None,
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    let alpha_inventory = inventory_report
        .systems
        .iter()
        .find(|system| system.system.name == "alpha")
        .unwrap();
    assert!(alpha_inventory.changes.iter().any(|change| {
        change.path.option.segments()
            == [
                "services".to_string(),
                "foo".to_string(),
                "enable".to_string(),
            ]
    }));

    let explain = nod_application::use_cases::explain_config::execute(
        &service,
        nod_application::use_cases::explain_config::ExplainRequest {
            repo: repo.to_path_buf(),
            option: OptionPath::new(vec!["services".into(), "foo".into(), "enable".into()])
                .unwrap(),
            surface: None,
            system: Some("alpha".to_string()),
            base: Some("HEAD".to_string()),
            raw: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(explain.systems.len(), 1);
    assert_eq!(explain.systems[0].system.name, "alpha");
    assert_eq!(explain.systems[0].state, DerivedState::EffectiveSole);
    assert!(explain.systems[0].base_observation.is_some());
    assert!(explain.reach.defined_on.contains(&"alpha".to_string()));
    assert!(explain.reach.defined_on.contains(&"beta".to_string()));

    // flake.lock bytes unchanged (and still absent if it was absent).
    let lock_after = std::fs::read(repo.join("flake.lock")).ok();
    assert_eq!(lock_before, lock_after);
    assert!(lock_after.is_none());
    // No untracked nod state was created in the repository.
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("flake.nix"));
    assert!(status.contains("untracked.txt"));
    assert!(!status.contains("flake.lock"));
}

use nod_domain::config_layer::DerivedState;

#[allow(clippy::too_many_arguments)]
async fn cfg3_admit(
    adapter: &NixOsSurfaceAdapter,
    source: &SourceState,
    system: &nod_domain::config_layer::SystemRef,
    env: &EvalEnvironment,
    path: Vec<&str>,
    op: nod_domain::config_intent::IntentOp,
    value: Value,
) -> Result<Observation, NodError> {
    let query = SurfaceQuery::Admissibility {
        path: OptionPath::new(path.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
        op,
        value: nod_domain::config_intent::IntentValue::literal(value),
    };
    adapter
        .query_base_view(source, system, &query, env, false)
        .await
}

const CFG3_FLAKE: &str = r#"{
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      loader = import ./nod/loader.nix;
      baseModule = { lib, ... }: {
        options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
        options.optScalar = lib.mkOption { type = lib.types.str; default = "default"; };
        options.optList = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
        options.optAttrs = lib.mkOption { type = lib.types.attrsOf lib.types.str; default = { }; };
        options.optApply = lib.mkOption { type = lib.types.int; default = 0; apply = x: x * 2; };
        options.optRecord = lib.mkOption {
          type = lib.types.submodule {
            options.name = lib.mkOption { type = lib.types.str; default = "none"; };
          };
          default = { };
        };
        options.system.build.toplevel = lib.mkOption {
          type = lib.types.unspecified;
          default = builtins.derivation {
            name = "cfg3-fake-device";
            system = "x86_64-linux";
            builder = "/bin/sh";
            args = [ "-c" "touch $out" ];
          };
        };
        config.optScalar = "hand";
        config.optList = [ "base" ];
        config.optAttrs = { base = "0"; };
      };
    in {
      nixosConfigurations.device = lib.evalModules {
        modules = [
          baseModule
          (loader { system = "device"; })
        ];
      };
    };
}
"#;

const CFG3_SET_BOOL: &str = r#"{"actor":"user:test","id":"set-bool","op":"set","path":["optBool"],"reason":"test intent set-bool","schema_version":1,"scope":{"systems":["device"]},"surface":"nixos","value":{"data":true,"kind":"literal"}}"#;
const CFG3_OVERRIDE_SCALAR: &str = r#"{"actor":"user:test","id":"override-scalar","op":"override","path":["optScalar"],"reason":"test intent override-scalar","schema_version":1,"scope":{"systems":["device"]},"surface":"nixos","value":{"data":"intent","kind":"literal"}}"#;
const CFG3_ADD_LIST: &str = r#"{"actor":"user:test","id":"add-list","op":"add","order":1500,"path":["optList"],"reason":"test intent add-list","schema_version":1,"scope":{"systems":["device"]},"surface":"nixos","value":{"data":["alpha"],"kind":"literal"}}"#;
const CFG3_SET_APPLY: &str = r#"{"actor":"user:test","id":"set-apply","op":"set","path":["optApply"],"reason":"test intent set-apply","schema_version":1,"scope":{"systems":["device"]},"surface":"nixos","value":{"data":5,"kind":"literal"}}"#;

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_cfg3_loader_admissibility_closure_and_base_view() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(repo.join("flake.nix"), CFG3_FLAKE).unwrap();
    std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
    std::fs::copy(
        root.join("nix/intent-loader/v1.nix"),
        repo.join("nod/loader.nix"),
    )
    .unwrap();
    std::fs::write(repo.join("nod/intents/set-bool.json"), CFG3_SET_BOOL).unwrap();
    std::fs::write(
        repo.join("nod/intents/override-scalar.json"),
        CFG3_OVERRIDE_SCALAR,
    )
    .unwrap();
    std::fs::write(repo.join("nod/intents/add-list.json"), CFG3_ADD_LIST).unwrap();
    std::fs::write(repo.join("nod/intents/set-apply.json"), CFG3_SET_APPLY).unwrap();
    std::fs::write(repo.join("nod/intents/.gitkeep"), "").unwrap();
    git(repo, &["add", "flake.nix", "flake.lock", "nod"]);
    git(repo, &["commit", "-qm", "cfg3 fixture"]);

    let source = SourceState {
        snapshot: SourceSnapshot {
            revision: "HEAD".into(),
            source_path: repo.to_path_buf(),
            digest: None,
            pinned: false,
        },
        dirty: false,
        untracked_count: 0,
        untracked_included: false,
        tree: None,
    };
    let evaluation = Arc::new(
        NixCliEvaluation::new(
            EvalLimits::default(),
            Some(RedactionRules::default()),
            "nod/intents",
        )
        .with_binary("nix"),
    );
    let adapter = NixOsSurfaceAdapter::new(evaluation.clone());
    let env = adapter.eval_environment(&source).await.unwrap();
    let systems = adapter.discover_systems(&source, &env).await.unwrap();
    assert_eq!(systems.len(), 1);
    let system = &systems[0];
    assert_eq!(system.name, "device");

    let Observation::Marker(marker) = adapter
        .query(&source, system, &SurfaceQuery::Marker, &env, false)
        .await
        .unwrap()
    else {
        panic!("expected marker");
    };
    assert!(marker.present);
    assert_eq!(
        marker.ids,
        vec!["add-list", "override-scalar", "set-apply", "set-bool"]
    );

    let Observation::LoaderInfo(loader) = adapter
        .query(&source, system, &SurfaceQuery::LoaderInfo, &env, false)
        .await
        .unwrap()
    else {
        panic!("expected loader info");
    };
    assert!(loader.present);
    assert_eq!(loader.version.as_deref(), Some("1"));
    assert_eq!(loader.system.as_deref(), Some("device"));
    assert_eq!(loader.enabled, Some(true));
    assert!(loader.digest_matches);
    assert_eq!(
        loader.digest.as_deref(),
        Some(nod_infrastructure::config_layer::loader::CANONICAL_LOADER_V1_DIGEST)
    );
    assert_eq!(adapter.loader_file_detection(&source), {
        nod_domain::config_layer::LoaderFileDetection::Canonical {
            version: "1".to_string(),
            digest: nod_infrastructure::config_layer::loader::CANONICAL_LOADER_V1_DIGEST
                .to_string(),
        }
    });

    // Base view: loader disabled, marker empty, system/version preserved.
    let Observation::LoaderInfo(base_loader) = adapter
        .query_base_view(&source, system, &SurfaceQuery::LoaderInfo, &env, false)
        .await
        .unwrap()
    else {
        panic!("expected base loader info");
    };
    assert!(base_loader.present);
    assert_eq!(base_loader.enabled, Some(false));
    assert!(base_loader.applied.is_empty());
    assert_eq!(base_loader.system.as_deref(), Some("device"));
    let Observation::Marker(base_marker) = adapter
        .query_base_view(&source, system, &SurfaceQuery::Marker, &env, false)
        .await
        .unwrap()
    else {
        panic!("expected base marker");
    };
    assert!(base_marker.present);
    assert!(base_marker.ids.is_empty());

    // Option values (set/override/add/apply) through the loader.
    let path_bool = OptionPath::new(vec!["optBool".into()]).unwrap();
    let Observation::Option { observation, .. } = adapter
        .query(
            &source,
            system,
            &SurfaceQuery::Option {
                path: path_bool.clone(),
                include_descriptor: true,
                include_definitions: true,
            },
            &env,
            false,
        )
        .await
        .unwrap()
    else {
        panic!("expected option");
    };
    assert_eq!(observation.value, ValueRepr::json(serde_json::json!(true)));
    assert_eq!(observation.effective_priority, Some(100));

    let path_apply = OptionPath::new(vec!["optApply".into()]).unwrap();
    let Observation::Option { observation, .. } = adapter
        .query(
            &source,
            system,
            &SurfaceQuery::Option {
                path: path_apply,
                include_descriptor: true,
                include_definitions: true,
            },
            &env,
            false,
        )
        .await
        .unwrap()
    else {
        panic!("expected option");
    };
    assert_eq!(observation.value, ValueRepr::json(serde_json::json!(10)));
    assert_eq!(
        observation.definitions[0].value,
        Some(ValueRepr::json(serde_json::json!(5)))
    );

    // Admissibility on the base view.
    macro_rules! admit {
        ($path:expr, $op:expr, $value:expr $(,)?) => {
            cfg3_admit(&adapter, &source, system, &env, $path, $op, $value).await
        };
    }
    let Observation::Admissibility(obs) = admit!(
        vec!["optBool"],
        nod_domain::config_intent::IntentOp::Set,
        serde_json::json!(true),
    )
    .unwrap() else {
        panic!("expected admissibility");
    };
    assert!(obs.declared && obs.type_accepts);
    assert_eq!(obs.collection, nod_domain::config_intent::Collection::None);

    let Observation::Admissibility(obs) = admit!(
        vec!["optList"],
        nod_domain::config_intent::IntentOp::Set,
        serde_json::json!([]),
    )
    .unwrap() else {
        panic!("expected admissibility");
    };
    assert_eq!(obs.collection, nod_domain::config_intent::Collection::List);
    assert!(obs.type_accepts);

    let Observation::Admissibility(obs) = admit!(
        vec!["optAttrs", "one"],
        nod_domain::config_intent::IntentOp::Set,
        serde_json::json!("1"),
    )
    .unwrap() else {
        panic!("expected admissibility");
    };
    assert!(obs.declared && obs.type_accepts);
    assert_eq!(obs.collection, nod_domain::config_intent::Collection::None);

    let Observation::Admissibility(obs) = admit!(
        vec!["optRecord", "name"],
        nod_domain::config_intent::IntentOp::Set,
        serde_json::json!("x"),
    )
    .unwrap() else {
        panic!("expected admissibility");
    };
    assert!(obs.declared && obs.type_accepts);

    let Observation::Admissibility(obs) = admit!(
        vec!["optBool"],
        nod_domain::config_intent::IntentOp::Set,
        serde_json::json!("not-bool"),
    )
    .unwrap() else {
        panic!("expected admissibility");
    };
    assert!(!obs.type_accepts);

    let Observation::Admissibility(obs) = admit!(
        vec!["missing", "path"],
        nod_domain::config_intent::IntentOp::Set,
        serde_json::json!(true),
    )
    .unwrap() else {
        panic!("expected admissibility");
    };
    assert!(!obs.declared);

    // Closure query (toplevel drvPath, assertions, warnings).
    let Observation::Closure(closure) = adapter
        .query(
            &source,
            system,
            &SurfaceQuery::SystemClosure {
                include_assertions: true,
            },
            &env,
            false,
        )
        .await
        .unwrap()
    else {
        panic!("expected closure");
    };
    assert!(closure.present);
    assert!(closure
        .drv_path
        .as_deref()
        .is_some_and(|path| path.ends_with(".drv")));
    assert!(closure.failed_assertions.is_empty());
    assert!(closure.warnings.is_empty());
    assert!(!closure.evaluation_failed);
}

const CFG3_OPTIONS_NIX: &str = r#"{ lib, ... }:
{
  options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
  options.optScalar = lib.mkOption { type = lib.types.str; default = "default"; };
  options.optList = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
  options.optAttrs = lib.mkOption { type = lib.types.attrsOf lib.types.str; default = { }; };
  options.optApply = lib.mkOption { type = lib.types.int; default = 0; apply = x: x * 2; };
  options.system.build.toplevel = lib.mkOption {
    type = lib.types.unspecified;
    default = builtins.derivation {
      name = "cfg3-fake-system";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" "touch $out" ];
    };
  };
}
"#;

const CFG3_HAND_NIX: &str = r#"{ lib, ... }:
{
  config.optScalar = "hand";
  config.optList = [ "base" ];
  config.optAttrs = { base = "0"; };
}
"#;

const CFG3_TWO_FLAKE_TEMPLATE: &str = r#"{
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      loader = import ./nod/loader.nix;
      device = lib.evalModules {
        modules = [
          ./options.nix
          ./hand.nix
          (loader { system = "device"; })
        ];
      };
      sibling = lib.evalModules {
        modules = [
          ./options.nix
          ./hand.nix
          (loader { system = "sibling"; })
          __SIBLING_MODULE__
        ];
      };
    in {
      nixosConfigurations = { inherit device sibling; };
    };
}
"#;

fn write_cfg3_two_system_repo(repo: &Path, sibling_module: &str) {
    git(repo, &["init", "-q"]);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(
        repo.join("flake.nix"),
        CFG3_TWO_FLAKE_TEMPLATE.replace("__SIBLING_MODULE__", sibling_module),
    )
    .unwrap();
    std::fs::write(repo.join("options.nix"), CFG3_OPTIONS_NIX).unwrap();
    std::fs::write(repo.join("hand.nix"), CFG3_HAND_NIX).unwrap();
    std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
    std::fs::copy(
        root.join("nix/intent-loader/v1.nix"),
        repo.join("nod/loader.nix"),
    )
    .unwrap();
    std::fs::write(repo.join("nod/intents/.gitkeep"), "").unwrap();
    std::fs::write(repo.join("note.txt"), "base\n").unwrap();
    git(
        repo,
        &[
            "add",
            "flake.nix",
            "flake.lock",
            "options.nix",
            "hand.nix",
            "note.txt",
            "nod",
        ],
    );
    git(repo, &["commit", "-qm", "base fixture"]);
}

fn write_and_stage_intents(repo: &Path, intents: &[(&str, &str)]) {
    for (name, body) in intents {
        std::fs::write(repo.join("nod/intents").join(name), body).unwrap();
    }
    let mut paths: Vec<String> = intents
        .iter()
        .map(|(name, _)| format!("nod/intents/{name}"))
        .collect();
    paths.sort();
    let mut args: Vec<&str> = vec!["add", "--"];
    args.extend(paths.iter().map(String::as_str));
    git(repo, &args);
}

fn cfg3_check_service() -> nod_application::config_layer::ConfigLayerService {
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
    nod_application::config_layer::ConfigLayerService::new(
        source_fetch,
        vec![adapter],
        "nod/intents",
        limits,
    )
    .with_redaction_rules(RedactionRules::default())
    .with_derivation_graph(Arc::new(
        nod_infrastructure::config_layer::AtermDerivationGraph::new(),
    ))
}

fn cfg3_full_request(repo: &Path, scope: &[&str], paths: &[&[&str]]) -> CheckRequest {
    CheckRequest {
        repo: repo.to_path_buf(),
        base: Some("HEAD".to_string()),
        surface: None,
        system: None,
        paths: paths
            .iter()
            .map(|segments| {
                OptionPath::new(segments.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
            })
            .collect(),
        raw: false,
        depth: CheckDepth::Full,
        base_source: None,
        scope_systems: Some(scope.iter().map(|s| s.to_string()).collect()),
        inventory: None,
        brings: false,
        compare_alternatives: false,
    }
}

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_cfg3_full_check_levels_proven_and_attribution() {
    use nod_domain::config_layer::{CheckStatus, DerivedState, ProofResult};

    // Good case: levels 0-4 proven, sibling closure unchanged.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_cfg3_two_system_repo(repo, "({ lib, ... }: { })");
    write_and_stage_intents(
        repo,
        &[
            ("set-bool.json", CFG3_SET_BOOL),
            ("override-scalar.json", CFG3_OVERRIDE_SCALAR),
            ("add-list.json", CFG3_ADD_LIST),
            ("set-apply.json", CFG3_SET_APPLY),
        ],
    );
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    let service = cfg3_check_service();
    let report = nod_application::use_cases::check_config::execute(
        &service,
        cfg3_full_request(
            repo,
            &["device"],
            &[&["optBool"], &["optScalar"], &["optList"], &["optApply"]],
        ),
    )
    .await
    .unwrap();
    assert_eq!(report.status, CheckStatus::Proven, "report: {report:?}");
    assert!(matches!(report.proof.schema_syntax, ProofResult::Proven));
    assert!(matches!(report.proof.structural, ProofResult::Proven));
    assert!(matches!(report.proof.value_paired, ProofResult::Proven));
    assert!(matches!(
        report.proof.isolation_target_path,
        ProofResult::Proven
    ));
    assert!(matches!(
        report.proof.isolation_closure,
        ProofResult::Proven
    ));
    assert!(matches!(report.proof.full_systems, ProofResult::Proven));
    let device = report
        .systems
        .iter()
        .find(|system| system.system.name == "device")
        .unwrap();
    let sibling = report
        .systems
        .iter()
        .find(|system| system.system.name == "sibling")
        .unwrap();
    assert!(device
        .full_system
        .as_ref()
        .and_then(|full| full.drv_path.as_deref())
        .is_some());
    assert_eq!(
        sibling.attribution,
        Some(nod_domain::config_intent::ClosureAttribution::Unchanged)
    );
    assert!(report
        .coverage
        .limitations
        .contains(&"option_diff_not_requested".to_string()));
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);

    // Shadowed/overrules-hand: base hand optScalar at priority 100, intent override.
    let device_bool = device
        .changes
        .iter()
        .find(|change| change.path.option == OptionPath::new(vec!["optBool".into()]).unwrap())
        .unwrap();
    assert!(device_bool.change.is_change());
    let device_apply = device
        .changes
        .iter()
        .find(|change| change.path.option == OptionPath::new(vec!["optApply".into()]).unwrap())
        .unwrap();
    assert_eq!(
        device_apply.candidate.as_ref().unwrap().value,
        ValueRepr::json(serde_json::json!(10))
    );
    let device_scalar = device
        .changes
        .iter()
        .find(|change| change.path.option == OptionPath::new(vec!["optScalar".into()]).unwrap())
        .unwrap();
    match &device_scalar.state {
        DerivedState::OverrulesHand {
            files,
            shadowed_hand,
        } => {
            assert!(
                files.iter().any(|file| file.ends_with("hand.nix")),
                "{files:?}"
            );
            assert!(shadowed_hand);
        }
        other => panic!("expected overrules_hand, got {other:?}"),
    }

    // Self-embedding sibling: source coupling attribution.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let sibling_self = r#"({ lib, ... }: {
      system.build.toplevel = lib.mkForce (builtins.derivation {
        name = "sibling-self";
        system = "x86_64-linux";
        builder = "/bin/sh";
        args = [ "-c" "touch $out" ];
        SELF = "${self.outPath}";
      });
    })"#;
    write_cfg3_two_system_repo(repo, sibling_self);
    write_and_stage_intents(repo, &[("set-bool.json", CFG3_SET_BOOL)]);
    let service = cfg3_check_service();
    let report = nod_application::use_cases::check_config::execute(
        &service,
        cfg3_full_request(repo, &["device"], &[&["optBool"]]),
    )
    .await
    .unwrap();
    assert_eq!(report.status, CheckStatus::Proven, "report: {report:?}");
    let sibling = report
        .systems
        .iter()
        .find(|system| system.system.name == "sibling")
        .unwrap();
    assert_eq!(
        sibling.attribution,
        Some(nod_domain::config_intent::ClosureAttribution::SourceCoupling)
    );
    assert_eq!(
        sibling.derivation_diff,
        Some(nod_domain::config_drv_diff::SystemDerivationDiff::SourceCouplingOnly)
    );
    assert_eq!(report.proof.isolation_closure, ProofResult::Proven);

    // Sibling reading another system config: cross-system reference failure.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let sibling_cross = r#"({ lib, config, ... }: {
      system.build.toplevel = lib.mkForce (builtins.derivation {
        name = "sibling-cross";
        system = "x86_64-linux";
        builder = "/bin/sh";
        args = [ "-c" "touch $out" ];
        OTHER = if device.config.optBool && config.nod.intents.enable then "on" else "off";
      });
    })"#;
    write_cfg3_two_system_repo(repo, sibling_cross);
    write_and_stage_intents(repo, &[("set-bool.json", CFG3_SET_BOOL)]);
    let service = cfg3_check_service();
    let report = nod_application::use_cases::check_config::execute(
        &service,
        cfg3_full_request(repo, &["device"], &[&["optBool"]]),
    )
    .await
    .unwrap();
    assert_eq!(report.status, CheckStatus::Failed, "report: {report:?}");
    let sibling = report
        .systems
        .iter()
        .find(|system| system.system.name == "sibling")
        .unwrap();
    assert_eq!(
        sibling.attribution,
        Some(nod_domain::config_intent::ClosureAttribution::CrossSystemReference)
    );
    assert!(matches!(
        &report.proof.isolation_closure,
        ProofResult::Failed { failures }
            if failures
                .iter()
                .any(|failure| failure.code == "cross_system_reference")
    ));
    assert!(sibling
        .derivation_diff
        .as_ref()
        .is_some_and(|diff| !diff.dependency_paths().is_empty()));
}

#[tokio::test]
#[ignore = "requires a working Nix installation"]
async fn real_nix_cfg3_full_check_untracked_intent_no_false_mismatch() {
    use nod_domain::config_layer::{CheckStatus, ProofResult};
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    write_cfg3_two_system_repo(repo, "({ lib, ... }: { })");
    // Tracked dirty edit so candidate is evaluated, plus an untracked intent.
    std::fs::write(repo.join("note.txt"), "edited\n").unwrap();
    std::fs::write(repo.join("nod/intents/set-bool.json"), CFG3_SET_BOOL).unwrap();
    let service = cfg3_check_service();
    let report = nod_application::use_cases::check_config::execute(
        &service,
        cfg3_full_request(repo, &["device"], &[&["optScalar"]]),
    )
    .await
    .unwrap();
    assert_eq!(report.candidate.untracked.count, 1);
    assert_eq!(
        report.status,
        CheckStatus::Proven,
        "untracked intent must not cause a false mismatch: {report:?}"
    );
    assert!(matches!(report.proof.structural, ProofResult::Proven));
}

#[tokio::test]
async fn fake_nix_definition_index_parses_metadata_digest_and_failed_namespaces() {
    use nod_domain::config_layer::{
        DeclarationOrigin, DefinitionIndexObservation, DefinitionOwner,
    };
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(
        source_path.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root"}"#,
    )
    .unwrap();
    let response = r#"{
  "entries": [
    {
      "path": ["a", "b"],
      "failed": false,
      "highestPrio": 100,
      "count": 2,
      "files": ["nod/intents/one.json", "modules/feature.nix", "/nix/store/abc-nixpkgs/nixos/modules/m.nix"],
      "filesTotal": 3,
      "declarations": ["modules/feature.nix"]
    },
    {"path": ["bad", "leaf"], "failed": true}
  ],
  "scanned": 3,
  "skippedInternal": 5,
  "truncated": false
}"#;
    let script = write_script(dir.path(), &eval_script(dir.path(), response));
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let observation = evaluation
        .execute(request(
            &source,
            SurfaceQuery::DefinitionIndex {
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap();
    let Observation::DefinitionIndex(DefinitionIndexObservation {
        entries,
        scanned,
        skipped_internal,
        truncated,
        failed,
    }) = observation
    else {
        panic!("expected definition index");
    };
    assert_eq!(scanned, 3);
    assert_eq!(skipped_internal, 5);
    assert!(!truncated);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].namespace, "bad");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].highest_prio, 100);
    assert_eq!(entries[0].definition_count, 2);
    assert_eq!(entries[0].files_total, 3);
    assert_eq!(entries[0].files_digest.len(), 64);
    assert_eq!(entries[0].declared_in, Some(DeclarationOrigin::Repo));
    assert!(entries[0].files.iter().any(|file| {
        file.file.as_deref() == Some("nod/intents/one.json") && file.owner == DefinitionOwner::Nod
    }));
    assert!(entries[0].files.iter().any(|file| {
        file.file.as_deref() == Some("<external>/nixos/modules/m.nix")
            && file.owner == DefinitionOwner::Hand
    }));
}

#[tokio::test]
async fn fake_nix_definition_index_retries_failing_namespaces() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(
        source_path.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root"}"#,
    )
    .unwrap();
    let body = r#"if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "eval" ]; then
  if printf '%s' "$*" | grep -qF 'builtins.attrNames optRoot'; then
    printf '["alpha","services"]\n'
  elif printf '%s' "$*" | grep -qF 'only = null;'; then
    echo "uncaught namespace error" >&2
    exit 1
  elif printf '%s' "$*" | grep -qF 'only = "alpha";'; then
    echo "uncaught alpha error" >&2
    exit 1
  elif printf '%s' "$*" | grep -qF 'only = "services";'; then
    printf '%s\n' '{"entries":[{"path":["services","demo"],"failed":false,"highestPrio":100,"count":1,"files":["modules/demo.nix"],"filesTotal":1,"declarations":["modules/demo.nix"]}],"scanned":1,"skippedInternal":0,"truncated":false}'
  else
    echo "unexpected eval" >&2
    exit 2
  fi
else
  echo "unexpected fake nix invocation: $*" >&2
  exit 2
fi"#;
    let script = write_script(dir.path(), body);
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let observation = evaluation
        .execute(request(
            &source,
            SurfaceQuery::DefinitionIndex {
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap();
    let Observation::DefinitionIndex(observation) = observation else {
        panic!("expected definition index");
    };
    assert_eq!(observation.failed.len(), 1);
    assert_eq!(observation.failed[0].namespace, "alpha");
    assert_eq!(observation.entries.len(), 1);
    assert_eq!(
        observation.entries[0].path,
        OptionPath::new(vec!["services".into(), "demo".into()]).unwrap()
    );
    assert_eq!(observation.scanned, 1);
}

#[tokio::test]
async fn fake_nix_option_values_bisects_failing_paths() {
    use nod_domain::config_layer::OptionValueBounds;
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(
        source_path.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root"}"#,
    )
    .unwrap();
    let body = r#"if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "eval" ]; then
  if printf '%s' "$*" | grep -qF 'bad'; then
    echo "aborted value" >&2
    exit 1
  fi
  printf '%s\n' '{"entries":[{"path":["a"],"present":true,"value":{"kind":"json","json":"1","reason":null,"truncated":false}},{"path":["bad"],"present":true,"value":{"kind":"json","json":"2","reason":null,"truncated":false}},{"path":["c"],"present":true,"value":{"kind":"json","json":"3","reason":null,"truncated":false}}]}'
else
  echo "unexpected fake nix invocation: $*" >&2
  exit 2
fi"#;
    let script = write_script(dir.path(), body);
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let paths = vec![
        OptionPath::new(vec!["a".into()]).unwrap(),
        OptionPath::new(vec!["bad".into()]).unwrap(),
        OptionPath::new(vec!["c".into()]).unwrap(),
    ];
    let observation = evaluation
        .execute(request(
            &source,
            SurfaceQuery::OptionValues {
                paths,
                bounds: OptionValueBounds::default(),
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap();
    let Observation::OptionValues(observation) = observation else {
        panic!("expected option values");
    };
    assert_eq!(observation.evaluations, 5);
    assert_eq!(observation.entries.len(), 3);
    assert!(matches!(
        &observation.entries[0].value,
        nod_domain::config_layer::ValueRepr::Json { value }
            if value == &serde_json::json!(1)
    ));
    assert!(matches!(
        &observation.entries[1].value,
        nod_domain::config_layer::ValueRepr::Unavailable { reason: Some(reason) }
            if reason == "value_query_aborted"
    ));
    assert!(!observation.entries[1].present);
    assert!(matches!(
        &observation.entries[2].value,
        nod_domain::config_layer::ValueRepr::Json { value }
            if value == &serde_json::json!(3)
    ));
}

#[tokio::test]
async fn fake_nix_option_values_caps_evaluations_and_output_bound() {
    use nod_domain::config_layer::{OptionValueBounds, ValueRepr};
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(
        source_path.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root"}"#,
    )
    .unwrap();
    let body = r#"if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "eval" ]; then
  echo "always failing" >&2
  exit 1
else
  echo "unexpected fake nix invocation: $*" >&2
  exit 2
fi"#;
    let script = write_script(dir.path(), body);
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let paths: Vec<OptionPath> = (0..20)
        .map(|index| OptionPath::new(vec![format!("p{index:02}")]).unwrap())
        .collect();
    let observation = evaluation
        .execute(request(
            &source,
            SurfaceQuery::OptionValues {
                paths,
                bounds: OptionValueBounds::default(),
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap();
    let Observation::OptionValues(observation) = observation else {
        panic!("expected option values");
    };
    assert_eq!(observation.evaluations, 24);
    assert_eq!(observation.entries.len(), 20);
    assert!(observation.entries.iter().all(|entry| matches!(
        &entry.value,
        ValueRepr::Unavailable { reason: Some(reason) } if reason == "value_query_aborted"
    )));

    // Output bound: valid JSON larger than the configured cap.
    let body = r#"if [ "$1" = "--version" ]; then
  printf 'nix (Lix, like Nix) 2.95.4\n'
elif [ "$1" = "eval" ]; then
  printf '%s\n' '{"entries":[{"path":["a"],"present":true,"value":{"kind":"json","json":"true","reason":null,"truncated":false}}]}'
else
  exit 2
fi"#;
    let script = write_script(dir.path(), body);
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let bounds = OptionValueBounds {
        max_output_bytes: 16,
        ..OptionValueBounds::default()
    };
    let observation = evaluation
        .execute(request(
            &source,
            SurfaceQuery::OptionValues {
                paths: vec![OptionPath::new(vec!["a".into()]).unwrap()],
                bounds,
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap();
    let Observation::OptionValues(observation) = observation else {
        panic!("expected option values");
    };
    assert_eq!(observation.evaluations, 1);
    assert!(matches!(
        &observation.entries[0].value,
        ValueRepr::Unavailable { reason: Some(reason) } if reason == "value_output_bound"
    ));
}

#[tokio::test]
async fn fake_nix_option_values_rejects_invalid_paths_before_eval() {
    use nod_domain::config_layer::OptionValueBounds;
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    let body = r#"echo "should not run" >&2
exit 1"#;
    let script = write_script(dir.path(), body);
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let error = evaluation
        .execute(request(
            &source,
            SurfaceQuery::OptionValues {
                paths: Vec::new(),
                bounds: OptionValueBounds::default(),
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(
        match error {
            NodError::ConfigLayer { code, .. } => code,
            other => panic!("unexpected error: {other}"),
        },
        "config.invalid_result"
    );
    let unsorted = vec![
        OptionPath::new(vec!["b".into()]).unwrap(),
        OptionPath::new(vec!["a".into()]).unwrap(),
    ];
    let error = evaluation
        .execute(request(
            &source,
            SurfaceQuery::OptionValues {
                paths: unsorted,
                bounds: OptionValueBounds::default(),
                counterfactual: Vec::new(),
            },
            false,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::ConfigLayer { code, .. } if code == "config.invalid_result"));
}

#[tokio::test]
async fn fake_nix_repo_option_index_parses_files_and_types() {
    use nod_domain::config_layer::RepoOptionIndexObservation;
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::write(
        source_path.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root"}"#,
    )
    .unwrap();
    let response = r#"{
  "entries": [
    {"path": ["feature", "enable"], "declarations": ["modules/feature.nix"], "typeName": "bool"},
    {"path": ["feature", "backup"], "declarations": ["modules/feature.nix"], "typeName": "bool"}
  ],
  "truncated": false
}"#;
    let script = write_script(dir.path(), &eval_script(dir.path(), response));
    let evaluation = NixCliEvaluation::new(
        EvalLimits::default(),
        Some(RedactionRules::default()),
        "nod/intents",
    )
    .with_binary(script.display().to_string());
    let source = source_state(&source_path, "cand");
    let observation = evaluation
        .execute(request(&source, SurfaceQuery::RepoOptionIndex, false))
        .await
        .unwrap();
    let Observation::RepoOptionIndex(RepoOptionIndexObservation { entries, truncated }) =
        observation
    else {
        panic!("expected repo option index");
    };
    assert!(!truncated);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].type_name, "bool");
    assert_eq!(entries[0].files, vec!["modules/feature.nix".to_string()]);
}
