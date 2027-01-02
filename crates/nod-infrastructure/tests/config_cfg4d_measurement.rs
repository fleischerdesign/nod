//! Ignored CFG-4d measurement gate: warm option-snapshot time, RSS and entry
//! count on a synthetic fixture and an optional nixfiles scratch copy.
//!
//! Run with:
//! `cargo test -p nod-infrastructure --test config_cfg4d_measurement -- --ignored --nocapture`
//! Optional `NIXFILES_SCRATCH=/path/to/nixfiles-scratch NIXFILES_SYSTEM=host`
//! measures one system of a read-only scratch copy (never the checkout).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use nod_domain::config_layer::{
    EvalEnvironment, EvalLimits, EvalRequest, Observation, OptionPath, OptionSnapshotBounds,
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
  config.optScalar = "base";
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

#[tokio::test]
#[ignore = "requires a working Nix installation and is the CFG-4d measurement gate"]
async fn measure_option_snapshot_warm() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    write_fixture(&fixture);
    let (root, system_name) = match (
        std::env::var("NIXFILES_SCRATCH").ok(),
        std::env::var("NIXFILES_SYSTEM").ok(),
    ) {
        (Some(scratch), Some(name)) if Path::new(&scratch).is_dir() => {
            (PathBuf::from(scratch), name)
        }
        _ => (fixture.clone(), "alpha".to_string()),
    };
    let bounds = OptionSnapshotBounds::default();
    let limits = EvalLimits::default();
    let evaluation = Arc::new(
        NixCliEvaluation::new(
            limits.clone(),
            Some(RedactionRules::default()),
            "nod/intents",
        )
        .with_binary("nix"),
    );
    let source = GitSourceFetch::new("nod/intents")
        .working_tree_source(&root)
        .await
        .unwrap_or_else(|_| source_state(&root));
    let sys = system(&system_name);
    let request = || EvalRequest {
        source: source.clone(),
        surface_id: "nixos".to_string(),
        system: Some(sys.clone()),
        query: SurfaceQuery::OptionSnapshot {
            bounds: bounds.clone(),
            counterfactual: Vec::new(),
        },
        env: EvalEnvironment::default(),
        raw: false,
        base_view: false,
    };
    let cold_start = Instant::now();
    let cold = evaluation.execute(request()).await.unwrap();
    let cold_secs = cold_start.elapsed().as_secs_f64();
    let warm_start = Instant::now();
    let warm = evaluation.execute(request()).await.unwrap();
    let warm_secs = warm_start.elapsed().as_secs_f64();
    let print = |label: &str, observation: &Observation, secs: f64| {
        if let Observation::OptionSnapshot(snapshot) = observation {
            println!(
                "measure {label}: root={} system={} seconds={secs:.3} entries={} scanned={} truncated={} failed_namespaces={}",
                root.display(),
                system_name,
                snapshot.entries.len(),
                snapshot.scanned,
                snapshot.truncated,
                snapshot.failed_namespaces.len()
            );
            println!("  failed_namespaces={:?}", snapshot.failed_namespaces);
            if let Some(entry) = snapshot
                .entries
                .iter()
                .find(|entry| entry.path == OptionPath::new(vec!["optBool".into()]).unwrap())
            {
                println!(
                    "  optBool declared_in={:?} files={:?} value={:?}",
                    entry.declared_in, entry.files, entry.value
                );
            }
        } else {
            panic!("expected option snapshot");
        }
    };
    print("cold", &cold, cold_secs);
    print("warm", &warm, warm_secs);
    println!("measure process peak RSS: {:?} kB", vm_hwm_kb());
    if warm_secs > 60.0 {
        println!("MEASUREMENT_GATE: exceeded (>60 s warm per system); fallback required");
    } else {
        println!("MEASUREMENT_GATE: within budget");
    }
}
