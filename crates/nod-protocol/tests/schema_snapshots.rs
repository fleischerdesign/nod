//! Committed JSON Schema snapshots for every protocol message type.
//!
//! Regenerate with `UPDATE_SCHEMAS=1 cargo test -p nod-protocol --test schema_snapshots`.

use std::path::PathBuf;

use nod_protocol::schemas::protocol_schemas;

#[test]
fn protocol_schema_snapshots_match_committed_files() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("reference")
        .join("schemas")
        .join("protocol");
    let update = std::env::var("UPDATE_SCHEMAS").as_deref() == Ok("1");
    if update {
        std::fs::create_dir_all(&root).unwrap();
    }
    let schemas = protocol_schemas();
    assert!(!schemas.is_empty());
    let mut names = std::collections::BTreeSet::new();
    for (name, schema) in schemas {
        assert!(names.insert(name.to_string()), "duplicate schema {name}");
        assert_eq!(
            schema.get("$schema").and_then(|value| value.as_str()),
            Some("https://json-schema.org/draft/2020-12/schema"),
            "{name} must declare JSON Schema 2020-12"
        );
        let path = root.join(format!("{name}.schema.json"));
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&schema).expect("schema serializes")
        );
        if update {
            std::fs::write(&path, &text).unwrap();
        } else {
            let committed = std::fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!(
                    "missing protocol schema {}: {error}; run UPDATE_SCHEMAS=1 cargo test -p nod-protocol --test schema_snapshots",
                    path.display()
                )
            });
            assert_eq!(
                committed, text,
                "protocol schema {} is stale; run UPDATE_SCHEMAS=1 cargo test -p nod-protocol --test schema_snapshots",
                path.display()
            );
        }
    }
}
