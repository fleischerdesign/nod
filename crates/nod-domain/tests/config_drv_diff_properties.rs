//! Deterministic property-style coverage for CFG-4c derivation diff (E9).

use std::collections::BTreeMap;

use nod_domain::config_drv_diff::{
    diff_derivations, DependencyPath, DerivationGraph, DerivationInput, DerivationNode,
    DerivationOutput, DerivationRootCause, RootCauseKind, SystemDerivationDiff, MAX_ROOT_CAUSES,
};
use nod_domain::config_layer::reason;

fn node(
    path: &str,
    name: &str,
    env: &[(&str, &str)],
    inputs: &[(&str, &[&str])],
) -> DerivationNode {
    DerivationNode {
        drv_path: path.to_string(),
        name: name.to_string(),
        outputs: vec![DerivationOutput {
            name: "out".to_string(),
            path: format!("{path}-out"),
            hash_algo: String::new(),
            hash: String::new(),
        }],
        input_drvs: inputs
            .iter()
            .map(|(path, outs)| DerivationInput {
                drv_path: path.to_string(),
                outputs: outs.iter().map(|out| out.to_string()).collect(),
            })
            .collect(),
        input_srcs: Vec::new(),
        system: "x86_64-linux".to_string(),
        builder: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), "touch $out".to_string()],
        env: env
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<BTreeMap<_, _>>(),
    }
}

fn graph(nodes: Vec<DerivationNode>) -> DerivationGraph {
    DerivationGraph {
        nodes: nodes
            .into_iter()
            .map(|node| (node.drv_path.clone(), node))
            .collect(),
        truncated: false,
        truncated_reason: None,
    }
}

#[test]
fn deterministic_pairing_propagation_and_redaction_over_generated_chains() {
    for depth in 1..=8usize {
        for variant in 0..8usize {
            let base_src = format!("/nix/store/base-source-{depth}-{variant}");
            let cand_src = format!("/nix/store/cand-source-{depth}-{variant}");
            let mut base_nodes = Vec::new();
            let mut cand_nodes = Vec::new();
            for level in 0..=depth {
                let base_path = format!("/nix/store/b-{depth}-{variant}-{level}.drv");
                let cand_path = format!("/nix/store/c-{depth}-{variant}-{level}.drv");
                let child_base = if level < depth {
                    Some(format!("/nix/store/b-{depth}-{variant}-{}.drv", level + 1))
                } else {
                    None
                };
                let child_cand = if level < depth {
                    Some(format!("/nix/store/c-{depth}-{variant}-{}.drv", level + 1))
                } else {
                    None
                };
                let base_inputs: Vec<(&str, &[&str])> = child_base
                    .as_deref()
                    .map(|path| vec![(path, &["out"][..])])
                    .unwrap_or_default();
                let cand_inputs: Vec<(&str, &[&str])> = child_cand
                    .as_deref()
                    .map(|path| vec![(path, &["out"][..])])
                    .unwrap_or_default();
                let name = format!("pkg-{level}");
                let mut base_env: Vec<(String, String)> = vec![
                    ("name".to_string(), name.clone()),
                    ("value".to_string(), format!("base-{level}")),
                    ("secret".to_string(), format!("never-print-{variant}")),
                ];
                let mut cand_env = base_env.clone();
                if level == depth {
                    match variant % 4 {
                        0 => {
                            // content change at leaf
                            cand_env[1].1 = format!("cand-{level}");
                        }
                        1 => {
                            // source-path-only change at leaf
                            base_env[2].1 = format!("{base_src}/leaf");
                            cand_env[2].1 = format!("{cand_src}/leaf");
                        }
                        2 => {
                            // identical except inputs (propagated)
                        }
                        _ => {
                            // content change in env key and args
                            cand_env[1].1 = format!("changed-{level}");
                            cand_env.push(("added".to_string(), "x".to_string()));
                        }
                    }
                }
                let base_node = node(
                    &base_path,
                    &name,
                    &base_env
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect::<Vec<_>>(),
                    &base_inputs,
                );
                let mut cand_node = node(
                    &cand_path,
                    &name,
                    &cand_env
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect::<Vec<_>>(),
                    &cand_inputs,
                );
                if level == depth && variant % 4 == 3 {
                    cand_node.args.push("--extra".to_string());
                }
                base_nodes.push(base_node);
                cand_nodes.push(cand_node);
            }
            let mut all = base_nodes;
            all.extend(cand_nodes);
            let g = graph(all);
            let root_base = format!("/nix/store/b-{depth}-{variant}-0.drv");
            let root_cand = format!("/nix/store/c-{depth}-{variant}-0.drv");
            let first = diff_derivations(&root_base, &root_cand, &g, &base_src, &cand_src);
            let second = diff_derivations(&root_base, &root_cand, &g, &base_src, &cand_src);
            assert_eq!(first, second, "determinism");
            let json = serde_json::to_string(&first).unwrap();
            assert!(!json.contains("never-print"), "{json}");
            assert!(!json.contains(&base_src));
            assert!(!json.contains(&cand_src));
            match variant % 4 {
                0 | 3 => match &first {
                    SystemDerivationDiff::Changed {
                        root_causes,
                        dependency_paths,
                        ..
                    } => {
                        assert_eq!(root_causes.len(), 1, "{first:?}");
                        assert_eq!(root_causes[0].derivation, format!("pkg-{depth}"));
                        assert_eq!(root_causes[0].kind, RootCauseKind::Content);
                        assert!(root_causes[0]
                            .fields
                            .iter()
                            .any(|field| field.starts_with("env:")));
                        assert_eq!(dependency_paths.len(), 1);
                        assert_eq!(dependency_paths[0].derivations.len(), depth + 1);
                    }
                    other => panic!("expected content change, got {other:?}"),
                },
                1 => assert_eq!(first, SystemDerivationDiff::SourceCouplingOnly),
                _ => {
                    // Variant 2 has identical env at every level and only
                    // mapped input drv paths differ; the root is structurally
                    // equal after mapping and no content root cause exists.
                    assert!(first.is_provable(), "{first:?}");
                }
            }
            let equal = diff_derivations(&root_base, &root_base, &g, &base_src, &cand_src);
            assert_eq!(equal, SystemDerivationDiff::Equal);
        }
    }
}

#[test]
fn bound_and_truncation_properties() {
    let base = node("/nix/store/b.drv", "root", &[("a", "1")], &[]);
    let cand = node("/nix/store/c.drv", "root", &[("a", "2")], &[]);
    let mut g = graph(vec![base, cand]);
    g.truncated = true;
    g.truncated_reason = Some(reason::DERIVATION_DIFF_BOUND_EXCEEDED.to_string());
    assert_eq!(
        diff_derivations("/nix/store/b.drv", "/nix/store/c.drv", &g, "", ""),
        SystemDerivationDiff::Unprovable {
            reason: nod_domain::config_layer::ProofReason::new(
                reason::DERIVATION_DIFF_BOUND_EXCEEDED
            )
        }
    );

    // Reporting bounds: many root causes truncate to 64 and flag.
    let mut base_root = node("/nix/store/br.drv", "root", &[], &[]);
    let mut cand_root = node("/nix/store/cr.drv", "root", &[], &[]);
    let mut nodes = Vec::new();
    let mut base_inputs = Vec::new();
    let mut cand_inputs = Vec::new();
    for index in 0..(MAX_ROOT_CAUSES + 10) {
        let bpath = format!("/nix/store/b{index}.drv");
        let cpath = format!("/nix/store/c{index}.drv");
        nodes.push(node(&bpath, &format!("c{index:03}"), &[("v", "a")], &[]));
        nodes.push(node(&cpath, &format!("c{index:03}"), &[("v", "b")], &[]));
        base_inputs.push((bpath, vec!["out".to_string()]));
        cand_inputs.push((cpath, vec!["out".to_string()]));
    }
    base_root.input_drvs = base_inputs
        .into_iter()
        .map(|(drv_path, outputs)| DerivationInput { drv_path, outputs })
        .collect();
    cand_root.input_drvs = cand_inputs
        .into_iter()
        .map(|(drv_path, outputs)| DerivationInput { drv_path, outputs })
        .collect();
    nodes.push(base_root);
    nodes.push(cand_root);
    let g = graph(nodes);
    match diff_derivations("/nix/store/br.drv", "/nix/store/cr.drv", &g, "", "") {
        SystemDerivationDiff::Changed {
            root_causes,
            dependency_paths,
            truncated,
        } => {
            assert!(truncated);
            assert_eq!(root_causes.len(), MAX_ROOT_CAUSES);
            assert!(dependency_paths.len() <= 16);
            let redacted: Vec<&DerivationRootCause> = root_causes.iter().collect();
            assert!(!redacted.is_empty());
            let paths: Vec<&DependencyPath> = dependency_paths.iter().collect();
            assert!(!paths.is_empty());
        }
        other => panic!("expected changed, got {other:?}"),
    }
}
