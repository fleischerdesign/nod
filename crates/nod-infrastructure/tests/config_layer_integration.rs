//! CFG-2 infrastructure contract tests (fake Nix CLI) and bounded real-Nix
//! fixture tests (ignored by default).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nod_domain::config_layer::{
    reason, DefinitionOwner, EvalEnvironment, EvalLimits, EvalRequest, Observation, OptionPath,
    RedactionRules, SourceState, SurfaceQuery, ValuePath, ValueRepr,
};
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::ports::config_layer::{EvaluationPort, SurfaceAdapterPort};
use nod_infrastructure::config_layer::{
    GitSourceFetch, InMemoryEvalCache, NixCliEvaluation, NixOsSurfaceAdapter,
};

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
    assert!(!adapter.capabilities().base_view);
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
