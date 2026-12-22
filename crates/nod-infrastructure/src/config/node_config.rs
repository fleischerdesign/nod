//! Node configuration file adapter.

use std::path::Path;

use nod_domain::errors::NodError;
use nod_domain::node_config::NodeConfig;

/// Reads and strictly validates a node configuration TOML file.
pub fn load(path: &Path) -> Result<NodeConfig, NodError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read node config {}: {error}",
            path.display()
        ))
    })?;
    NodeConfig::parse(&raw).map_err(|error| {
        NodError::config(format!("invalid node config {}: {error}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_reads_and_validates_a_node_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.toml");
        std::fs::write(&path, "[capabilities]\nenabled = [\"exec.status\"]\n").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.capabilities.enabled.len(), 1);
    }

    #[test]
    fn load_rejects_unknown_fields_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.toml");
        std::fs::write(&path, "bogus = true\n").unwrap();
        assert!(load(&path).is_err());
        assert!(load(&dir.path().join("missing.toml")).is_err());
    }
}
