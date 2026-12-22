//! Committed JSON Schema snapshots for every catalog input and output envelope.
//!
//! Regenerate with `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.

use std::path::PathBuf;

use nod::application::catalog::catalog;
use nod::domain::capability::{CapabilityDescriptor, NodeDescriptor};
use nod::domain::node_config::NodeConfig;

#[test]
fn schema_snapshots_match_committed_files() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("docs")
        .join("reference")
        .join("schemas");
    let update = std::env::var("UPDATE_SCHEMAS").as_deref() == Ok("1");
    if update {
        std::fs::create_dir_all(&root).unwrap();
    }

    for spec in catalog() {
        let descriptor = spec.descriptor();
        for (suffix, schema) in [
            ("input", &descriptor.input_schema),
            ("output", &descriptor.output_schema),
        ] {
            let name = format!("{}.{}.json", spec.id.as_str(), suffix);
            check_schema(&root, &name, schema, update);
        }
    }

    let node_config = serde_json::to_value(schemars::schema_for!(NodeConfig)).unwrap();
    let node_descriptor = serde_json::to_value(schemars::schema_for!(NodeDescriptor)).unwrap();
    let capability_descriptor =
        serde_json::to_value(schemars::schema_for!(CapabilityDescriptor)).unwrap();
    check_schema(&root, "node-config.schema.json", &node_config, update);
    check_schema(
        &root,
        "node-descriptor.schema.json",
        &node_descriptor,
        update,
    );
    check_schema(
        &root,
        "node-capability-descriptor.schema.json",
        &capability_descriptor,
        update,
    );
}

fn check_schema(root: &std::path::Path, name: &str, schema: &serde_json::Value, update: bool) {
    let path = root.join(name);
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(schema).expect("schema serializes")
    );
    if update {
        std::fs::write(&path, &text).unwrap();
    } else {
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "missing schema snapshot {}: {error}; run UPDATE_SCHEMAS=1 cargo test --test schema_snapshots",
                path.display()
            )
        });
        assert_eq!(
            committed,
            text,
            "schema snapshot {} is stale; run UPDATE_SCHEMAS=1 cargo test --test schema_snapshots",
            path.display()
        );
    }
}
