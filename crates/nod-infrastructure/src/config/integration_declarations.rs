//! Fleet declaration adapter for integration operations.

use std::path::Path;

use async_trait::async_trait;

use crate::config::fleet;
use crate::config::toml_config::TomlConfigStore;
use nod_application::desired_validation::validate_declarations;
use nod_domain::desired::{Desired, DesiredSource};
use nod_domain::errors::NodError;
use nod_domain::ports::integration_runtime::{IntegrationDeclaration, IntegrationDeclarationPort};

/// Loads integration declarations from the flake output or `.nod.toml`.
#[derive(Debug, Default)]
pub struct FleetIntegrationDeclarations;

impl FleetIntegrationDeclarations {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl IntegrationDeclarationPort for FleetIntegrationDeclarations {
    async fn declarations(
        &self,
        flake_path: &Path,
        config: Option<&Path>,
    ) -> Result<Vec<IntegrationDeclaration>, NodError> {
        let store = match config {
            Some(path) => TomlConfigStore::from_file(path)?,
            None => TomlConfigStore::new(flake_path)?,
        };
        let loaded = fleet::load(flake_path, &store).await?;
        let mut declarations: Vec<IntegrationDeclaration> = loaded
            .integrations
            .into_iter()
            .map(|(name, integration)| IntegrationDeclaration {
                name,
                command: integration.command,
                settings: integration
                    .settings
                    .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
                desired: integration.desired,
                apply: integration.apply.unwrap_or(false),
                interval_secs: integration.interval_secs.unwrap_or(300),
                timeout_secs: integration.timeout_secs.unwrap_or(60),
                order: integration.order.unwrap_or_default(),
                env: integration.env,
                env_files: integration.env_files,
                policy: integration.policy.unwrap_or_default(),
                depends_on: integration.depends_on,
                failure_policy: integration.failure_policy.unwrap_or_default(),
                runs_on: integration.runs_on,
            })
            .collect();
        declarations.sort_by(|left, right| left.name.cmp(&right.name));

        // Cross-integration ownership checks need every desired document,
        // including file-backed ones, so declarations are validated as one set.
        let mut resolved = Vec::new();
        for declaration in &declarations {
            if let Some(source) = &declaration.desired {
                let desired = fleet::resolve_desired(source).map_err(|error| {
                    NodError::config(format!(
                        "integration `{}` has invalid desired state: {error}",
                        declaration.name
                    ))
                })?;
                resolved.push((declaration.name.clone(), desired));
            }
        }
        validate_declarations(&resolved)?;
        Ok(declarations)
    }

    fn resolve_desired(&self, source: &DesiredSource) -> Result<Desired, NodError> {
        fleet::resolve_desired(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::provider::IntegrationOrder;

    #[tokio::test]
    async fn declarations_load_from_a_file_with_every_declared_field() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("desired.json"),
            r#"{"resources":[{"kind":"example.record","id":"demo","attributes":{"value":"dry-run"}}]}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("secrets.env"), "NOD_TEST_TOKEN=secret\n").unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[integrations.example]
command = "/bin/true"
desired = "desired.json"
apply = true
interval_secs = 120
timeout_secs = 90
env = ["NOD_TEST_TOKEN"]
env_files = ["secrets.env"]

[integrations.example.settings]
state = "/tmp/example-state.json"

[integrations.example.policy]
max_deletions = 2
protect = ["demo"]
"#,
        )
        .unwrap();

        let declarations = FleetIntegrationDeclarations::new()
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
        assert_eq!(declaration.order, IntegrationOrder::Independent);
        assert_eq!(declaration.env, vec!["NOD_TEST_TOKEN".to_string()]);
        assert_eq!(declaration.env_files, vec![dir.path().join("secrets.env")]);
        assert_eq!(declaration.policy.max_deletions, 2);
        assert!(declaration.policy.is_protected("demo"));
        assert_eq!(
            declaration.settings["state"].as_str(),
            Some("/tmp/example-state.json")
        );
        let source = declaration.desired.as_ref().expect("desired is declared");
        let desired = FleetIntegrationDeclarations::new()
            .resolve_desired(source)
            .unwrap();
        assert_eq!(desired.resources.len(), 1);
    }

    #[tokio::test]
    async fn a_missing_desired_file_names_the_integration() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[integrations.broken]
command = "/bin/true"
desired = "missing.json"
"#,
        )
        .unwrap();

        let error = FleetIntegrationDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .expect_err("a missing declaration must fail validation");
        let message = error.to_string();
        assert!(message.contains("broken"), "{message}");
        assert!(message.contains("missing.json"), "{message}");
    }

    #[tokio::test]
    async fn declarations_are_sorted_by_name_and_dependencies_are_validated() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[integrations.zeta]
command = "/bin/true"
order = "before-hosts"

[integrations.alpha]
command = "/bin/true"
order = "after-hosts"
depends_on = ["zeta"]
failure_policy = "continue"
runs_on = "self-host"
"#,
        )
        .unwrap();

        let declarations = FleetIntegrationDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .unwrap();
        let names: Vec<&str> = declarations
            .iter()
            .map(|declaration| declaration.name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
        assert_eq!(declarations[0].depends_on, vec!["zeta".to_string()]);
        assert_eq!(
            declarations[0].failure_policy,
            nod_domain::provider::IntegrationFailurePolicy::Continue
        );
        assert_eq!(declarations[0].runs_on.as_deref(), Some("self-host"));

        std::fs::write(
            &config,
            r#"
[integrations.alpha]
command = "/bin/true"
order = "before-hosts"
depends_on = ["missing"]
"#,
        )
        .unwrap();
        let error = FleetIntegrationDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .expect_err("unknown dependency must fail");
        assert!(error.to_string().contains("missing"), "{error}");
    }

    #[tokio::test]
    async fn duplicate_resource_ownership_across_integrations_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("one.json"),
            r#"{"resources":[{"kind":"example.record","id":"same","attributes":{}}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("two.json"),
            r#"{"absence":[],"resources":[],"absent":[{"kind":"example.record","id":"same"}]}"#,
        )
        .unwrap();
        let config = dir.path().join(".nod.toml");
        std::fs::write(
            &config,
            r#"
[integrations.one]
command = "/bin/true"
desired = "one.json"

[integrations.two]
command = "/bin/true"
desired = "two.json"
"#,
        )
        .unwrap();
        let error = FleetIntegrationDeclarations::new()
            .declarations(dir.path(), Some(&config))
            .await
            .expect_err("duplicate ownership must fail");
        let message = error.to_string();
        assert!(message.contains("one"), "{message}");
        assert!(message.contains("two"), "{message}");
        assert!(message.contains("example.record:same"), "{message}");
    }
}
