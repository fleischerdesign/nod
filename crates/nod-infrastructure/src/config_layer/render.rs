//! Readable Nix preview rendering for CFG-3 intents (spec §18, A11/A20).
//!
//! Rendering is preview-only: generated Nix is never committed as the managed
//! form. All string escaping goes through the evaluator's
//! [`quote_nix_string`](super::evaluation::quote_nix_string).

use serde_json::Value;

use nod_domain::config_intent::{IntentDocument, IntentOp, IntentSet};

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

fn render_definition(document: &IntentDocument) -> String {
    let path = render_path(document.path.segments());
    let data = document.value.data();
    let value = match document.op {
        IntentOp::Set => render_nix_value(data),
        IntentOp::Override => format!("lib.mkForce {}", render_nix_value(data)),
        IntentOp::Add => {
            if data.is_array() {
                format!(
                    "lib.mkOrder {} {}",
                    document.order.unwrap_or(1500),
                    render_nix_value(data)
                )
            } else {
                render_nix_value(data)
            }
        }
    };
    format!("{path} = {value};")
}

/// Renders the applicable intent set for one system as a readable Nix module
/// preview. Output is deterministic (ids sorted, keys sorted).
pub fn render_intent_set(intent_set: &IntentSet, system: &str) -> String {
    let mut out = String::new();
    out.push_str("# nod intent preview (loader v1; not committed)\n");
    out.push_str(&format!("# system: {}\n", quote_nix_string(system)));
    out.push_str("{ lib, ... }:\n");
    out.push_str("{\n");
    let applicable: Vec<&IntentDocument> = intent_set
        .documents
        .values()
        .filter(|document| document.scope.systems.iter().any(|name| name == system))
        .collect();
    if applicable.is_empty() {
        out.push_str("  config = lib.mkMerge [ ];\n");
    } else {
        out.push_str("  config = lib.mkMerge [\n");
        for document in applicable {
            out.push_str(&format!(
                "    # {}: {} {}\n",
                document.id,
                document.op.as_str(),
                document.path.display_dotted()
            ));
            out.push_str(&format!("    {{ {} }}\n", render_definition(document)));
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
            scope: IntentScope {
                systems: vec![system.to_string()],
            },
            path: OptionPath::new(path.iter().map(|segment| segment.to_string())).unwrap(),
            op,
            value: IntentValue::literal(data),
            reason: "preview test".to_string(),
            actor: "user:test".to_string(),
            order,
            provenance: None,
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
        let expected = r#"# nod intent preview (loader v1; not committed)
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
