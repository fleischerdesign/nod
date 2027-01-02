//! Ignored CFG-4d F26 measurement gate: warm DefinitionIndex time/RSS/bytes
//! and 256-path OptionValues timing on a synthetic fixture and an optional
//! nixfiles scratch copy (never the checkout).
//!
//! Run with:
//! `cargo test -p nod-infrastructure --test config_cfg4d_measurement -- --ignored --nocapture`
//! Optional nixfiles scratch measurement:
//! `NIXFILES_SCRATCH=/tmp/.../nixfiles-scratch NIXFILES_SYSTEM=cld-edge-01
//!  cargo test -p nod-infrastructure --test config_cfg4d_measurement measure_definition_index_nixfiles -- --ignored --nocapture`

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use nod_domain::config_layer::{
    EvalEnvironment, EvalLimits, EvalRequest, Observation, OptionPath, OptionValueBounds,
    RedactionRules, SourceState, SurfaceQuery, SystemRef,
};
use nod_domain::gitops::SourceSnapshot;
use nod_domain::ports::config_layer::{EvaluationPort, SourceFetchPort};
use nod_infrastructure::config_layer::{GitSourceFetch, NixCliEvaluation};

const FLAKE: &str = r#"{
  description = "cfg4d measurement fixture";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      mk = name: feature: lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          ./modules/base.nix
          (import ./modules/feature.nix { inherit feature; })
          ({ ... }: {
            system.stateVersion = "24.11";
            fileSystems."/" = { device = "/dev/null"; fsType = "ext4"; };
            boot.loader.grub.enable = false;
            networking.hostName = name;
          })
        ];
      };
    in {
      nixosConfigurations.alpha = mk "alpha" true;
      nixosConfigurations.beta = mk "beta" false;
    };
}
"#;

const BASE: &str = r#"{ lib, ... }: {
  options.optScalar = lib.mkOption { type = lib.types.str; default = "base"; };
  options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
  options.abortDefault = lib.mkOption {
    type = lib.types.bool;
    default = builtins.abort "definition index must not force defaults";
  };
  options.bench = builtins.listToAttrs (map (i:
    let name = "k${toString i}"; in {
      name = name;
      value = lib.mkOption { type = lib.types.int; default = 0; };
    }) (lib.range 0 299));
  config.optScalar = "base";
  config.bench = builtins.listToAttrs (map (i:
    let name = "k${toString i}"; in { name = name; value = i; }) (lib.range 0 299));
}
"#;

const FEATURE: &str = r#"{ feature }: { lib, config, ... }: {
  options.feature.enable = lib.mkOption { type = lib.types.bool; default = false; };
  options.feature.backup = lib.mkOption { type = lib.types.bool; default = false; };
  options.feature.retain = lib.mkOption { type = lib.types.int; default = 7; };
  config = lib.mkIf feature {
    feature.enable = true;
    feature.backup = true;
    feature.retain = 14;
    optBool = true;
  };
}
"#;

fn write_fixture(repo: &Path) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(repo.join("flake.nix"), FLAKE).unwrap();
    std::fs::create_dir_all(repo.join("modules")).unwrap();
    std::fs::write(repo.join("modules/base.nix"), BASE).unwrap();
    std::fs::write(repo.join("modules/feature.nix"), FEATURE).unwrap();
}

fn source_state(path: &Path) -> SourceState {
    SourceState {
        snapshot: SourceSnapshot {
            revision: "measure".to_string(),
            source_path: path.to_path_buf(),
            digest: Some("sha256-measure".to_string()),
            pinned: false,
        },
        dirty: false,
        untracked_count: 0,
        untracked_included: false,
        tree: Some("tree-measure".to_string()),
    }
}

fn system(name: &str) -> SystemRef {
    SystemRef {
        surface_id: "nixos".to_string(),
        name: name.to_string(),
        closure_attr: format!("nixosConfigurations.{name}.config.system.build.toplevel"),
    }
}

fn vm_hwm_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
}

fn child_maxrss_kb() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let status = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) };
    if status == 0 {
        usage.ru_maxrss as u64
    } else {
        0
    }
}

fn evaluation() -> Arc<NixCliEvaluation> {
    Arc::new(
        NixCliEvaluation::new(
            EvalLimits::default(),
            Some(RedactionRules::default()),
            "nod/intents",
        )
        .with_binary("nix"),
    )
}

fn index_request(source: &SourceState, sys: &SystemRef) -> EvalRequest {
    EvalRequest {
        source: source.clone(),
        surface_id: "nixos".to_string(),
        system: Some(sys.clone()),
        query: SurfaceQuery::DefinitionIndex {
            counterfactual: Vec::new(),
        },
        env: EvalEnvironment::default(),
        raw: false,
        base_view: false,
    }
}

fn print_index(
    label: &str,
    root: &Path,
    system_name: &str,
    seconds: f64,
    observation: &Observation,
) {
    if let Observation::DefinitionIndex(index) = observation {
        let output_bytes = serde_json::to_vec(index)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        let failed: Vec<&str> = index
            .failed
            .iter()
            .map(|failure| failure.namespace.as_str())
            .collect();
        println!(
            "measure index {label}: root={} system={system_name} seconds={seconds:.3} entries={} scanned={} skipped_internal={} truncated={} failed={failed:?} observation_bytes={output_bytes}",
            root.display(),
            index.entries.len(),
            index.scanned,
            index.skipped_internal,
            index.truncated,
        );
    } else {
        panic!("expected definition index");
    }
}

#[tokio::test]
#[ignore = "requires a working Nix installation and is the CFG-4d F26 measurement gate"]
async fn measure_definition_index_and_option_values() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    write_fixture(&fixture);
    let source = GitSourceFetch::new("nod/intents")
        .working_tree_source(&fixture)
        .await
        .unwrap_or_else(|_| source_state(&fixture));
    let sys = system("alpha");
    let eval = evaluation();

    let cold_start = Instant::now();
    let cold = eval.execute(index_request(&source, &sys)).await.unwrap();
    let cold_secs = cold_start.elapsed().as_secs_f64();
    let warm_start = Instant::now();
    let warm = eval.execute(index_request(&source, &sys)).await.unwrap();
    let warm_secs = warm_start.elapsed().as_secs_f64();
    print_index("cold", &fixture, "alpha", cold_secs, &cold);
    print_index("warm", &fixture, "alpha", warm_secs, &warm);
    println!(
        "measure child_maxrss_kb={} vm_hwm_kb={:?}",
        child_maxrss_kb(),
        vm_hwm_kb()
    );

    let Observation::DefinitionIndex(index) = &warm else {
        panic!("expected definition index");
    };
    // F26 required functional check: fixture index completes with failed: [].
    assert!(
        index.failed.is_empty(),
        "F26 functional check failed: index failed namespaces {:?}",
        index
            .failed
            .iter()
            .map(|failure| failure.namespace.clone())
            .collect::<Vec<_>>()
    );
    assert!(!index.truncated, "fixture index was truncated");
    if warm_secs > 60.0 || child_maxrss_kb() > 2 * 1024 * 1024 {
        println!("MEASUREMENT_GATE_INDEX: HARD STOP (>60 s or >2 GB)");
    } else if warm_secs > 15.0 || child_maxrss_kb() > 1_500 * 1024 {
        println!("MEASUREMENT_GATE_INDEX: between accept and hard stop");
    } else {
        println!("MEASUREMENT_GATE_INDEX: within accept budget");
    }

    // OptionValues 256 paths (bench ints, no bisection expected).
    let bench_paths: Vec<OptionPath> = index
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .filter(|path| path.segments().first().map(String::as_str) == Some("bench"))
        .take(256)
        .collect();
    assert_eq!(
        bench_paths.len(),
        256,
        "fixture must expose 256 bench paths"
    );
    let mut sorted_paths = bench_paths;
    sorted_paths.sort();
    sorted_paths.dedup();
    let values_start = Instant::now();
    let values = eval
        .execute(EvalRequest {
            source: source.clone(),
            surface_id: "nixos".to_string(),
            system: Some(sys.clone()),
            query: SurfaceQuery::OptionValues {
                paths: sorted_paths,
                bounds: OptionValueBounds::default(),
                counterfactual: Vec::new(),
            },
            env: EvalEnvironment::default(),
            raw: false,
            base_view: false,
        })
        .await
        .unwrap();
    let values_secs = values_start.elapsed().as_secs_f64();
    let Observation::OptionValues(values) = &values else {
        panic!("expected option values");
    };
    let output_bytes = serde_json::to_vec(values)
        .map(|bytes| bytes.len())
        .unwrap_or(0);
    println!(
        "measure values256: root={} system=alpha seconds={values_secs:.3} entries={} evaluations={} observation_bytes={output_bytes}",
        fixture.display(),
        values.entries.len(),
        values.evaluations,
    );
    println!("measure child_maxrss_kb={}", child_maxrss_kb());
    assert_eq!(
        values.evaluations, 1,
        "OptionValues must not bisect fixture paths"
    );
    assert_eq!(values.entries.len(), 256);
    if values_secs > 30.0 {
        println!("MEASUREMENT_GATE_VALUES: HARD STOP (>30 s)");
    } else if values_secs > 10.0 {
        println!("MEASUREMENT_GATE_VALUES: between accept and hard stop");
    } else {
        println!("MEASUREMENT_GATE_VALUES: within accept budget");
    }
}

#[tokio::test]
#[ignore = "requires a working nixfiles scratch copy (never the checkout) and real Nix"]
async fn measure_definition_index_nixfiles() {
    let Ok(scratch) = std::env::var("NIXFILES_SCRATCH") else {
        println!("measure nixfiles skipped: NIXFILES_SCRATCH not set");
        return;
    };
    let system_name =
        std::env::var("NIXFILES_SYSTEM").unwrap_or_else(|_| "cld-edge-01".to_string());
    let root = PathBuf::from(&scratch);
    if !root.is_dir() {
        println!("measure nixfiles skipped: scratch directory missing: {scratch}");
        return;
    }
    let source = GitSourceFetch::new("nod/intents")
        .working_tree_source(&root)
        .await
        .unwrap_or_else(|_| source_state(&root));
    let sys = system(&system_name);
    let eval = evaluation();
    let cold_start = Instant::now();
    let cold = eval.execute(index_request(&source, &sys)).await;
    let cold_secs = cold_start.elapsed().as_secs_f64();
    match cold {
        Ok(observation) => {
            print_index("cold", &root, &system_name, cold_secs, &observation);
            let warm_start = Instant::now();
            let warm = eval.execute(index_request(&source, &sys)).await;
            let warm_secs = warm_start.elapsed().as_secs_f64();
            match warm {
                Ok(observation) => {
                    print_index("warm", &root, &system_name, warm_secs, &observation);
                    println!("measure nixfiles child_maxrss_kb={}", child_maxrss_kb());
                    if warm_secs > 60.0 {
                        println!("MEASUREMENT_GATE_NIXFILES: HARD STOP (>60 s)");
                    } else if warm_secs > 30.0 {
                        println!("MEASUREMENT_GATE_NIXFILES: between accept and hard stop");
                    } else {
                        println!("MEASUREMENT_GATE_NIXFILES: within accept budget");
                    }
                }
                Err(error) => {
                    println!("measure nixfiles warm error class={error} seconds={warm_secs:.3}")
                }
            }
        }
        Err(error) => {
            println!(
                "measure nixfiles cold error class={error} seconds={cold_secs:.3} (expected not_evaluated(definition_index_unavailable) for IFD hosts)"
            );
        }
    }
}
