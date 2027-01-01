//! Readable Nix preview rendering for CFG-3 intents (spec §18, A11/A20).
//!
//! Rendering is preview-only: generated Nix is never committed as the managed
//! form. All string escaping goes through the evaluator's
//! [`quote_nix_string`](super::evaluation::quote_nix_string).

use serde_json::Value;

use nod_domain::config_intent::{
    canonical_compact_value, IntentDocument, IntentOp, IntentSet, IntentValue, ModuleRef,
};

use super::evaluation::quote_nix_string;

fn is_simple_attr(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-')) {
        return false;
    }
    !matches!(
        segment,
        "if" | "then" | "else" | "let" | "in" | "rec" | "inherit" | "with" | "assert" | "or"
    )
}

/// Renders one Nix attribute-name segment (quoting when needed).
pub fn nix_attr_segment(segment: &str) -> String {
    if is_simple_attr(segment) {
        segment.to_string()
    } else {
        quote_nix_string(segment)
    }
}

/// Renders a JSON literal value as Nix source.
pub fn render_nix_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => quote_nix_string(text),
        Value::Array(items) => {
            if items.is_empty() {
                "[ ]".to_string()
            } else {
                format!(
                    "[ {} ]",
                    items
                        .iter()
                        .map(render_nix_value)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                "{ }".to_string()
            } else {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by(|left, right| left.0.cmp(right.0));
                let body = entries
                    .into_iter()
                    .map(|(key, item)| {
                        format!("{} = {};", nix_attr_segment(key), render_nix_value(item))
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{{ {body} }}")
            }
        }
    }
}

fn render_path(segments: &[String]) -> String {
    segments
        .iter()
        .map(|segment| nix_attr_segment(segment))
        .collect::<Vec<_>>()
        .join(".")
}

fn render_package_ref(attr: &[String]) -> String {
    let mut out = String::from("pkgs");
    for segment in attr {
        out.push('.');
        out.push_str(&quote_nix_string(segment));
    }
    out
}

fn requires_pkgs(document: &IntentDocument) -> bool {
    matches!(document.value, Some(IntentValue::Package(_)))
}

fn render_value_for_document(document: &IntentDocument) -> String {
    match &document.value {
        Some(IntentValue::Literal(data)) => render_nix_value(data),
        Some(IntentValue::Package(package)) => {
            if package.is_list() {
                format!(
                    "[ {} ]",
                    package
                        .attrs()
                        .iter()
                        .map(|attr| render_package_ref(attr))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            } else {
                package
                    .attrs()
                    .first()
                    .map(|attr| render_package_ref(attr))
                    .unwrap_or_else(|| "null".to_string())
            }
        }
        None => "null".to_string(),
    }
}

fn render_definition(document: &IntentDocument) -> Option<String> {
    let path = render_path(
        document
            .path
            .as_ref()
            .map(|path| path.segments())
            .unwrap_or(&[]),
    );
    let value_expr = render_value_for_document(document);
    let value = match document.op {
        IntentOp::Set => value_expr,
        IntentOp::Override => format!("lib.mkForce {value_expr}"),
        IntentOp::Add => {
            let list_add = match &document.value {
                Some(IntentValue::Literal(data)) => data.is_array(),
                Some(IntentValue::Package(package)) => package.is_list(),
                None => false,
            };
            if list_add {
                format!(
                    "lib.mkOrder {} {value_expr}",
                    document.order.unwrap_or(1500)
                )
            } else {
                value_expr
            }
        }
        IntentOp::ExcludeModule => return None,
    };
    Some(format!("{path} = {value};"))
}

fn render_disabled_modules(module: &ModuleRef) -> String {
    let key = match module.kind {
        nod_domain::config_intent::ModuleKind::RepoPath => {
            format!(
                "(../. + {})",
                quote_nix_string(&format!("/{}", module.path))
            )
        }
        nod_domain::config_intent::ModuleKind::ModulesPath => quote_nix_string(&module.path),
    };
    format!("disabledModules = [ {key} ];")
}

/// Renders the frozen standalone module format (CFG-4a B12, CFG-4b C23)
/// covering the given systems. The output keeps the loader call interface
/// (`{ system, ... }:`), contains one module per applicable intent in reverse
/// sorted-id order (as loader), has no `mkIf enable` and declares no
/// `nod.intents` options. Deterministic for a given set and system list.
pub fn render_frozen_module(intent_set: &IntentSet, systems: &[String]) -> String {
    use super::loader::FROZEN_MODULE_HEADER;
    let mut unique: Vec<String> = systems.to_vec();
    unique.sort();
    unique.dedup();
    let mut out = String::new();
    out.push_str(FROZEN_MODULE_HEADER);
    out.push_str(" (generated by nod config freeze; hand-owned after freeze)\n");
    out.push_str("{ system, ... }:\n");
    out.push_str("{ lib, ... }:\n");
    out.push_str("let\n");
    out.push_str("  bySystem = {\n");
    for system in &unique {
        out.push_str(&format!("    {} = [\n", quote_nix_string(system)));
        let applicable: Vec<&IntentDocument> = intent_set
            .documents
            .values()
            .rev()
            .filter(|document| document.scope.systems.iter().any(|name| name == system))
            .collect();
        for document in applicable {
            if document.op == IntentOp::ExcludeModule {
                if let Some(module) = &document.module {
                    out.push_str(&format!(
                        "      ({{ lib, ... }}: {{ {} }})\n",
                        render_disabled_modules(module)
                    ));
                }
                continue;
            }
            let Some(definition) = render_definition(document) else {
                continue;
            };
            if requires_pkgs(document) {
                out.push_str(&format!(
                    "      ({{ lib, pkgs, ... }}: {{ config = {{ {} }}; }})\n",
                    definition
                ));
            } else {
                out.push_str(&format!(
                    "      ({{ lib, ... }}: {{ config = {{ {} }}; }})\n",
                    definition
                ));
            }
        }
        out.push_str("    ];\n");
    }
    out.push_str("  };\n");
    out.push_str("in\n");
    out.push_str("{ imports = bySystem.${system} or [ ]; }\n");
    out
}

/// Renders the applicable intent set for one system as a readable Nix module
/// preview. Output is deterministic (ids sorted, keys sorted).
pub fn render_intent_set(intent_set: &IntentSet, system: &str) -> String {
    let applicable: Vec<&IntentDocument> = intent_set
        .documents
        .values()
        .filter(|document| document.scope.systems.iter().any(|name| name == system))
        .collect();
    let any_package = applicable.iter().any(|document| requires_pkgs(document));
    let mut out = String::new();
    out.push_str("# nod intent preview (loader v2; not committed)\n");
    out.push_str(&format!("# system: {}\n", quote_nix_string(system)));
    if any_package {
        out.push_str("{ lib, pkgs, ... }:\n");
    } else {
        out.push_str("{ lib, ... }:\n");
    }
    out.push_str("{\n");
    let exclusions: Vec<&IntentDocument> = applicable
        .iter()
        .copied()
        .filter(|document| document.op == IntentOp::ExcludeModule)
        .collect();
    if !exclusions.is_empty() {
        out.push_str("  imports = [\n");
        for document in &exclusions {
            if let Some(module) = &document.module {
                out.push_str(&format!(
                    "    # {}: exclude-module {}:{}\n",
                    document.id,
                    module.kind.as_str(),
                    module.path
                ));
                out.push_str(&format!(
                    "    ({{ lib, ... }}: {{ {} }})\n",
                    render_disabled_modules(module)
                ));
            }
        }
        out.push_str("  ];\n");
    }
    let definitions: Vec<&IntentDocument> = applicable
        .iter()
        .copied()
        .filter(|document| document.op != IntentOp::ExcludeModule)
        .collect();
    if definitions.is_empty() {
        out.push_str("  config = lib.mkMerge [ ];\n");
    } else {
        out.push_str("  config = lib.mkMerge [\n");
        for document in definitions {
            let target = document
                .path
                .as_ref()
                .map(|path| path.display_dotted())
                .unwrap_or_default();
            out.push_str(&format!(
                "    # {}: {} {}\n",
                document.id,
                document.op.as_str(),
                target
            ));
            if let Some(selector) = &document.scope.selector {
                let selector_value = canonical_compact_value(&selector.to_value());
                out.push_str(&format!(
                    "    # selector: {} resolved={}\n",
                    selector_value,
                    document.scope.systems.join(",")
                ));
            }
            if let Some(definition) = render_definition(document) {
                out.push_str(&format!("    {{ {definition} }}\n"));
            }
        }
        out.push_str("  ];\n");
    }
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config_intent::{IntentId, IntentScope, IntentValue};
    use nod_domain::config_layer::OptionPath;

    fn document(
        id: &str,
        system: &str,
        path: &[&str],
        op: IntentOp,
        data: Value,
        order: Option<u32>,
    ) -> IntentDocument {
        IntentDocument {
            schema_version: 1,
            id: IntentId::parse(id).unwrap(),
            surface: "nixos".to_string(),
            scope: IntentScope::new(vec![system.to_string()]),
            path: Some(OptionPath::new(path.iter().map(|segment| segment.to_string())).unwrap()),
            op,
            value: Some(IntentValue::literal(data)),
            reason: "preview test".to_string(),
            actor: "user:test".to_string(),
            order,
            provenance: None,
            module: None,
            freeze: None,
        }
    }

    fn set() -> IntentSet {
        let mut set = IntentSet::new();
        set.set_document(document(
            "add-list-a",
            "device",
            &["list"],
            IntentOp::Add,
            serde_json::json!(["a", "b"]),
            Some(500),
        ));
        set.set_document(document(
            "override-scalar",
            "device",
            &["a", "b"],
            IntentOp::Override,
            serde_json::json!("x\"y${z}"),
            None,
        ));
        set.set_document(document(
            "set-bool",
            "device",
            &["a", "c-d"],
            IntentOp::Set,
            serde_json::json!({"k": [1, true, null], "q": "hello"}),
            None,
        ));
        set.set_document(document(
            "set-other",
            "other",
            &["a", "other"],
            IntentOp::Set,
            serde_json::json!(1),
            None,
        ));
        set
    }

    #[test]
    fn preview_renders_sorted_readable_nix_for_one_system() {
        let rendered = render_intent_set(&set(), "device");
        let expected = r#"# nod intent preview (loader v2; not committed)
# system: "device"
{ lib, ... }:
{
  config = lib.mkMerge [
    # add-list-a: add list
    { list = lib.mkOrder 500 [ "a" "b" ]; }
    # override-scalar: override a.b
    { a.b = lib.mkForce "x\"y\${z}"; }
    # set-bool: set a.c-d
    { a.c-d = { k = [ 1 true null ]; q = "hello"; }; }
  ];
}
"#;
        assert_eq!(rendered, expected);
        assert_eq!(rendered, render_intent_set(&set(), "device"));
        assert!(!rendered.contains("set-other"));
    }

    #[test]
    fn frozen_module_golden_output_and_ordering() {
        let rendered = render_frozen_module(&set(), &["device".to_string(), "other".to_string()]);
        let expected = r#"# nod frozen module v1 (generated by nod config freeze; hand-owned after freeze)
{ system, ... }:
{ lib, ... }:
let
  bySystem = {
    "device" = [
      ({ lib, ... }: { config = { a.c-d = { k = [ 1 true null ]; q = "hello"; }; }; })
      ({ lib, ... }: { config = { a.b = lib.mkForce "x\"y\${z}"; }; })
      ({ lib, ... }: { config = { list = lib.mkOrder 500 [ "a" "b" ]; }; })
    ];
    "other" = [
      ({ lib, ... }: { config = { a.other = 1; }; })
    ];
  };
in
{ imports = bySystem.${system} or [ ]; }
"#;
        assert_eq!(rendered, expected);
        assert_eq!(
            rendered,
            render_frozen_module(&set(), &["other".to_string(), "device".to_string()])
        );
        assert!(!rendered.contains("mkIf"));
        assert!(!rendered.contains("nod.intents"));
    }

    #[test]
    fn frozen_module_fixture_matches_renderer_output() {
        let mut set = IntentSet::new();
        for raw in [
            include_str!(
                "../../../../tests/fixtures/intent-existing-repo/intents/add-optlist.json"
            ),
            include_str!(
                "../../../../tests/fixtures/intent-existing-repo/intents/set-optbool.json"
            ),
            include_str!(
                "../../../../tests/fixtures/intent-existing-repo/intents/set-optscalar.json"
            ),
        ] {
            set.set_document(IntentDocument::from_json_str(raw).unwrap());
        }
        let rendered = render_frozen_module(&set, &["alpha".to_string(), "beta".to_string()]);
        let fixture = include_str!("../../../../tests/fixtures/intent-existing-repo/frozen.nix");
        assert_eq!(rendered, fixture);
    }

    #[test]
    fn frozen_module_empty_set_still_declares_systems() {
        let rendered = render_frozen_module(&IntentSet::new(), &["device".to_string()]);
        assert!(rendered.contains("\"device\" = [\n    ];"));
        assert!(rendered.contains("{ imports = bySystem.${system} or [ ]; }"));
    }

    #[test]
    fn preview_handles_empty_and_quoted_paths() {
        let empty = render_intent_set(&IntentSet::new(), "device");
        assert!(empty.contains("config = lib.mkMerge [ ];"));
        let mut set = IntentSet::new();
        set.set_document(document(
            "set-attr",
            "device",
            &["a.b", "if"],
            IntentOp::Set,
            serde_json::json!(false),
            None,
        ));
        let rendered = render_intent_set(&set, "device");
        assert!(rendered.contains(r#""a.b"."if" = false;"#));
    }
}
