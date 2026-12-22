//! Fleet declaration adapter for provider operations.

use std::path::Path;

use async_trait::async_trait;

use crate::domain::config::CliOverrides;
use crate::domain::desired::{Desired, DesiredSource};
use crate::domain::errors::NodError;
use crate::domain::ports::provider_runtime::{ProviderDeclaration, ProviderDeclarationPort};
use crate::infrastructure::config::fleet;
use crate::infrastructure::config::toml_config::TomlConfigStore;

/// Loads provider declarations from the flake output or `.nod.toml`.
#[derive(Debug, Default)]
pub struct FleetProviderDeclarations;

impl FleetProviderDeclarations {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderDeclarationPort for FleetProviderDeclarations {
    async fn declarations(
        &self,
        flake_path: &Path,
        config: Option<&Path>,
    ) -> Result<Vec<ProviderDeclaration>, NodError> {
        let store = match config {
            Some(path) => TomlConfigStore::from_file(path, CliOverrides::default())?,
            None => TomlConfigStore::new(flake_path, CliOverrides::default())?,
        };
        let loaded = fleet::load(flake_path, &store).await?;
        let mut declarations: Vec<ProviderDeclaration> = loaded
            .providers
            .into_iter()
            .map(|(name, provider)| ProviderDeclaration {
                name,
                command: provider.command,
                settings: provider
                    .settings
                    .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
                desired: provider.desired,
                apply: provider.apply.unwrap_or(false),
                interval_secs: provider.interval_secs.unwrap_or(300),
                timeout_secs: provider.timeout_secs.unwrap_or(60),
                order: provider.order.unwrap_or_default(),
                env: provider.env,
                policy: provider.policy.unwrap_or_default(),
            })
            .collect();
        declarations.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(declarations)
    }

    fn resolve_desired(&self, source: &DesiredSource) -> Result<Desired, NodError> {
        fleet::resolve_desired(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::provider::ProviderOrder;

    #[tokio::test]
    async fn declarations_load_from_a_file_with_every_declared_field() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("desired.json"),
            r#"{"resources":[{"kind":"example.record","id":"demo","attributes":{"value":"dry-run"}}]}"#,
        )
        .unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[providers.example]
command = "/bin/true"
desired = "desired.json"
apply = true
interval_secs = 120
timeout_secs = 90
env = ["NOD_TEST_TOKEN"]

[providers.example.settings]
state = "/tmp/example-state.json"

[providers.example.policy]
max_deletions = 2
protect = ["demo"]
"#,
        )
        .unwrap();

        let declarations = FleetProviderDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .unwrap();
        assert_eq!(declarations.len(), 1);
        let declaration = &declarations[0];
        assert_eq!(declaration.name, "example");
        assert_eq!(declaration.command, Path::new("/bin/true"));
        assert!(declaration.apply);
        assert_eq!(declaration.interval_secs, 120);
        assert_eq!(declaration.timeout_secs, 90);
        assert_eq!(declaration.order, ProviderOrder::Independent);
        assert_eq!(declaration.env, vec!["NOD_TEST_TOKEN".to_string()]);
        assert_eq!(declaration.policy.max_deletions, 2);
        assert!(declaration.policy.is_protected("demo"));
        assert_eq!(
            declaration.settings["state"].as_str(),
            Some("/tmp/example-state.json")
        );
        let source = declaration.desired.as_ref().expect("desired is declared");
        let desired = FleetProviderDeclarations::new()
            .resolve_desired(source)
            .unwrap();
        assert_eq!(desired.resources.len(), 1);
    }

    #[tokio::test]
    async fn a_missing_desired_file_names_the_provider() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[providers.broken]
command = "/bin/true"
desired = "missing.json"
"#,
        )
        .unwrap();

        let declarations = FleetProviderDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .unwrap();
        let source = declarations[0].desired.as_ref().unwrap();
        let error = FleetProviderDeclarations::new()
            .resolve_desired(source)
            .expect_err("a missing declaration must fail");
        assert!(error.to_string().contains("missing.json"), "{error}");
    }

    #[tokio::test]
    async fn declarations_are_sorted_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[providers.zeta]
command = "/bin/true"

[providers.alpha]
command = "/bin/true"
"#,
        )
        .unwrap();

        let declarations = FleetProviderDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .unwrap();
        let names: Vec<&str> = declarations
            .iter()
            .map(|declaration| declaration.name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
    }
}
