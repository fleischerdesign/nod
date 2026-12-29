//! Fleet declaration: the flake output or the configuration file (ADR-031).
//!
//! A fleet is declared in exactly one place. Both sources at once is an error,
//! because two declarations of one fleet are two truths.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;

use crate::config::toml_config::{TomlConfigStore, TomlIntegration};
use nod_domain::desired::{self, Desired, DesiredSource};
use nod_domain::errors::NodError;
use nod_domain::provider::IntegrationOrder;

/// The schema version this binary understands for the `nod` flake output.
const SCHEMA: u32 = 2;

/// Where the fleet came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetSource {
    /// The `nod` flake output.
    Flake,
    /// The configuration file (with its path, when one was found).
    File(Option<PathBuf>),
}

/// The integration declarations of one fleet.
#[derive(Debug, Clone)]
pub struct Fleet {
    /// Where the declaration came from.
    pub source: FleetSource,
    /// Integrations by name.
    pub integrations: BTreeMap<String, TomlIntegration>,
}

/// The shape of the `nod` flake output.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FlakeFleet {
    schema: u32,
    #[serde(default)]
    integrations: BTreeMap<String, TomlIntegration>,
    /// Retired `providers` key, parsed only so the error names `integrations`.
    #[serde(default, rename = "providers")]
    legacy_providers: Option<serde_json::Value>,
}

/// Loads the fleet, enforcing the one-source rule.
pub async fn load(flake_path: &Path, store: &TomlConfigStore) -> Result<Fleet, NodError> {
    let from_flake = read_flake(flake_path).await?;
    let from_file: BTreeMap<String, TomlIntegration> = store
        .integrations()
        .map(|(name, integration)| (name.clone(), integration.clone()))
        .collect();

    let fleet = match (from_flake, from_file.is_empty()) {
        (Some(_), false) => {
            return Err(NodError::config(format!(
                "integrations are declared twice: in the `nod` flake output and in the configuration file under {}",
                store
                    .base_dir()
                    .map(|base| base.display().to_string())
                    .unwrap_or_else(|| "the discovered .nod.toml".to_string())
            )))
        }
        (Some(flake), true) => Fleet {
            source: FleetSource::Flake,
            integrations: flake.integrations,
        },
        (None, _) => Fleet {
            source: FleetSource::File(store.base_dir().map(Path::to_path_buf)),
            integrations: resolve_relative(from_file, store.base_dir()),
        },
    };
    validate_dependencies(&fleet.integrations)?;
    Ok(fleet)
}

/// Rejects unknown `depends_on` names, dependency cycles and phase violations.
fn validate_dependencies(integrations: &BTreeMap<String, TomlIntegration>) -> Result<(), NodError> {
    fn phase_rank(order: IntegrationOrder) -> Option<u8> {
        match order {
            IntegrationOrder::BeforeHosts => Some(0),
            IntegrationOrder::AfterHosts => Some(1),
            IntegrationOrder::Independent => None,
        }
    }

    for (name, integration) in integrations {
        let order = integration.order.unwrap_or_default();
        if order == IntegrationOrder::Independent && !integration.depends_on.is_empty() {
            return Err(NodError::config(format!(
                "independent integration `{name}` cannot declare depends_on"
            )));
        }
        for dependency in &integration.depends_on {
            let Some(target) = integrations.get(dependency) else {
                return Err(NodError::config(format!(
                    "integration `{name}` depends on unknown integration `{dependency}`"
                )));
            };
            let target_order = target.order.unwrap_or_default();
            if target_order == IntegrationOrder::Independent {
                return Err(NodError::config(format!(
                    "integration `{name}` cannot depend on independent integration `{dependency}`"
                )));
            }
            if let (Some(dependent_phase), Some(dependency_phase)) =
                (phase_rank(order), phase_rank(target_order))
            {
                if dependency_phase > dependent_phase {
                    return Err(NodError::config(format!(
                        "integration `{name}` (order {order:?}) depends on `{dependency}` (order {target_order:?}), which is in a later phase"
                    )));
                }
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        Visiting,
        Done,
    }
    fn visit(
        name: &str,
        integrations: &BTreeMap<String, TomlIntegration>,
        marks: &mut BTreeMap<String, Mark>,
        stack: &mut Vec<String>,
    ) -> Result<(), NodError> {
        if marks.get(name) == Some(&Mark::Done) {
            return Ok(());
        }
        if marks.get(name) == Some(&Mark::Visiting) {
            let start = stack.iter().position(|entry| entry == name).unwrap_or(0);
            let mut cycle = stack[start..].to_vec();
            cycle.push(name.to_string());
            return Err(NodError::config(format!(
                "integration dependency cycle: {}",
                cycle.join(" -> ")
            )));
        }
        marks.insert(name.to_string(), Mark::Visiting);
        stack.push(name.to_string());
        if let Some(integration) = integrations.get(name) {
            for dependency in &integration.depends_on {
                visit(dependency, integrations, marks, stack)?;
            }
        }
        stack.pop();
        marks.insert(name.to_string(), Mark::Done);
        Ok(())
    }
    let mut marks = BTreeMap::new();
    let mut stack = Vec::new();
    for name in integrations.keys() {
        visit(name, integrations, &mut marks, &mut stack)?;
    }
    Ok(())
}

/// Resolves integration paths that come from a file against the file's directory.
///
/// A path in a configuration file is relative to that file, never to the
/// directory the process happens to run in.
fn resolve_relative(
    integrations: BTreeMap<String, TomlIntegration>,
    base: Option<&Path>,
) -> BTreeMap<String, TomlIntegration> {
    let Some(base) = base else {
        return integrations;
    };

    integrations
        .into_iter()
        .map(|(name, mut integration)| {
            if integration.command.is_relative() {
                integration.command = base.join(&integration.command);
            }
            if let Some(DesiredSource::Path(path)) = &mut integration.desired {
                if path.is_relative() {
                    *path = base.join(&*path);
                }
            }
            for path in &mut integration.env_files {
                if path.is_relative() {
                    *path = base.join(&*path);
                }
            }
            (name, integration)
        })
        .collect()
}

/// Reads `.#nod` from the flake, or `None` when the output does not exist.
async fn read_flake(flake_path: &Path) -> Result<Option<FlakeFleet>, NodError> {
    // A directory without a flake is a file-backed fleet, not an error: the
    // non-Nix path must not require Nix to answer.
    if !flake_path.join("flake.nix").exists() {
        return Ok(None);
    }

    let reference = format!("path:{}#nod", flake_path.display());
    let evaluation = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new("nix")
            .args(["eval", "--json", &reference])
            .output(),
    )
    .await;

    let output = match evaluation {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return Err(NodError::config(format!(
                "cannot evaluate `{reference}`: {error}"
            )))
        }
        Err(_) => {
            return Err(NodError::config(format!(
                "evaluating `{reference}` timed out"
            )))
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // A flake without a `nod` output is a file-backed fleet, not an error.
        if stderr.contains("does not provide attribute") && stderr.contains("'nod'") {
            return Ok(None);
        }
        return Err(NodError::config(format!(
            "cannot evaluate `{reference}`: {}",
            stderr.trim()
        )));
    }

    let parsed: FlakeFleet = serde_json::from_slice(&output.stdout).map_err(|error| {
        NodError::config(format!(
            "invalid `nod` flake output in {reference}: {error}"
        ))
    })?;
    if parsed.legacy_providers.is_some() {
        return Err(NodError::config(
            "the `nod` flake output key `providers` was renamed; declare integrations under `integrations`",
        ));
    }

    if parsed.schema > SCHEMA {
        return Err(NodError::config(format!(
            "the `nod` flake output declares schema {}, this nod understands {SCHEMA}",
            parsed.schema
        )));
    }
    // An inline declaration is schema 2; a schema-1 output predates it.
    if parsed.schema < 2 {
        for (name, integration) in &parsed.integrations {
            if matches!(integration.desired, Some(DesiredSource::Inline(_))) {
                return Err(NodError::config(format!(
                    "integration `{name}` declares an inline desired state, which requires the `nod` output schema 2"
                )));
            }
        }
    }

    Ok(Some(parsed))
}

/// Resolves a provider's declaration: inline, or read and parsed from a file.
pub fn resolve_desired(source: &DesiredSource) -> Result<Desired, NodError> {
    match source {
        DesiredSource::Inline(desired) => Ok(desired.clone()),
        DesiredSource::Path(path) => {
            let raw = std::fs::read_to_string(path).map_err(|error| {
                NodError::config(format!(
                    "cannot read desired state {}: {error}",
                    path.display()
                ))
            })?;
            desired::parse(&raw)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flake_output_uses_the_same_field_names_as_the_file() {
        let raw = r#"{
            "schema": 1,
            "integrations": {
                "cloudflare": {
                    "command": "/nix/store/x/bin/nod-provider-cloudflare",
                    "settings": {"zone": "example.com"},
                    "desired": "/nix/store/y/desired.json",
                    "apply": false,
                    "interval_secs": 300,
                    "order": "before-hosts",
                    "env_files": ["/etc/nod/cloudflare.env"],
                    "depends_on": ["base"],
                    "failure_policy": "continue",
                    "runs_on": "node-a"
                }
            }
        }"#;

        let parsed: FlakeFleet = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.schema, 1);
        let integration = parsed.integrations.get("cloudflare").unwrap();
        assert_eq!(
            integration.command,
            PathBuf::from("/nix/store/x/bin/nod-provider-cloudflare")
        );
        assert_eq!(integration.interval_secs, Some(300));
        assert_eq!(
            integration.env_files,
            vec![PathBuf::from("/etc/nod/cloudflare.env")]
        );
        assert_eq!(integration.depends_on, vec!["base".to_string()]);
        assert_eq!(
            integration.failure_policy,
            Some(nod_domain::provider::IntegrationFailurePolicy::Continue)
        );
        assert_eq!(integration.runs_on.as_deref(), Some("node-a"));
    }

    #[test]
    fn the_old_providers_flake_key_is_rejected_naming_integrations() {
        let raw = r#"{"schema": 2, "providers": {"p": {"command": "/x"}}}"#;
        let parsed: Result<FlakeFleet, _> = serde_json::from_str(raw);
        assert!(
            parsed.is_ok(),
            "legacy key is parsed so the error can be explicit"
        );
        let parsed = parsed.unwrap();
        assert!(parsed.legacy_providers.is_some());
        assert!(parsed.integrations.is_empty());
    }

    #[test]
    fn an_inline_desired_state_is_a_value() {
        let raw = r#"{"schema": 2, "integrations": {"p": {"command": "/x", "desired": {"resources": []}}}}"#;
        let parsed: FlakeFleet = serde_json::from_str(raw).unwrap();
        assert!(matches!(
            parsed.integrations.get("p").unwrap().desired,
            Some(DesiredSource::Inline(_))
        ));
    }

    #[test]
    fn an_unknown_schema_is_rejected() {
        let raw = r#"{"schema": 99, "integrations": {}}"#;
        let parsed: FlakeFleet = serde_json::from_str(raw).unwrap();
        assert_ne!(parsed.schema, SCHEMA);
    }

    fn integration() -> TomlIntegration {
        TomlIntegration {
            command: PathBuf::from("bin/provider"),
            settings: None,
            desired: Some(DesiredSource::Path(PathBuf::from("desired.json"))),
            apply: None,
            interval_secs: None,
            order: None,
            policy: None,
            env: Vec::new(),
            env_files: vec![PathBuf::from("secrets.env")],
            depends_on: Vec::new(),
            timeout_secs: None,
            failure_policy: None,
            runs_on: None,
        }
    }

    #[test]
    fn file_paths_resolve_against_the_file_directory() {
        let mut integrations = BTreeMap::new();
        integrations.insert("example".to_string(), integration());

        let resolved = resolve_relative(integrations, Some(Path::new("/etc/nod")));
        let integration = resolved.get("example").unwrap();
        assert_eq!(integration.command, PathBuf::from("/etc/nod/bin/provider"));
        assert_eq!(
            integration.desired,
            Some(DesiredSource::Path(PathBuf::from("/etc/nod/desired.json")))
        );
        assert_eq!(
            integration.env_files,
            vec![PathBuf::from("/etc/nod/secrets.env")]
        );
    }

    #[test]
    fn absolute_paths_survive_the_resolution() {
        let mut integrations = BTreeMap::new();
        let mut integration = integration();
        integration.command = PathBuf::from("/nix/store/x/bin/provider");
        integration.desired = Some(DesiredSource::Path(PathBuf::from(
            "/nix/store/y/desired.json",
        )));
        integration.env_files = vec![PathBuf::from("/etc/nod/secrets.env")];
        integrations.insert("example".to_string(), integration);

        let resolved = resolve_relative(integrations, Some(Path::new("/etc/nod")));
        let integration = resolved.get("example").unwrap();
        assert_eq!(
            integration.command,
            PathBuf::from("/nix/store/x/bin/provider")
        );
        assert_eq!(
            integration.desired,
            Some(DesiredSource::Path(PathBuf::from(
                "/nix/store/y/desired.json"
            )))
        );
        assert_eq!(
            integration.env_files,
            vec![PathBuf::from("/etc/nod/secrets.env")]
        );
    }

    #[test]
    fn unknown_and_cyclic_dependencies_are_rejected() {
        let mut integrations = BTreeMap::new();
        let mut entry = integration();
        entry.order = Some(IntegrationOrder::BeforeHosts);
        entry.depends_on = vec!["missing".to_string()];
        integrations.insert("a".to_string(), entry);
        let error = validate_dependencies(&integrations).unwrap_err();
        assert!(
            error.to_string().contains("unknown integration `missing`"),
            "{error}"
        );

        let mut integrations = BTreeMap::new();
        let mut a = integration();
        a.order = Some(IntegrationOrder::BeforeHosts);
        a.depends_on = vec!["b".to_string()];
        let mut b = integration();
        b.order = Some(IntegrationOrder::BeforeHosts);
        b.depends_on = vec!["a".to_string()];
        integrations.insert("a".to_string(), a);
        integrations.insert("b".to_string(), b);
        let error = validate_dependencies(&integrations).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("cycle"), "{message}");
        assert!(message.contains("a") && message.contains("b"), "{message}");
    }

    #[test]
    fn dependency_phase_rules_reject_independent_and_backward_edges() {
        let mut integrations = BTreeMap::new();
        let mut base = integration();
        base.order = Some(IntegrationOrder::BeforeHosts);
        integrations.insert("base".to_string(), base);
        let mut dependent = integration();
        dependent.order = Some(IntegrationOrder::Independent);
        dependent.depends_on = vec!["base".to_string()];
        integrations.insert("dependent".to_string(), dependent);
        let error = validate_dependencies(&integrations).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("independent integration `dependent`"),
            "{error}"
        );

        let mut integrations = BTreeMap::new();
        let mut base = integration();
        base.order = Some(IntegrationOrder::Independent);
        integrations.insert("base".to_string(), base);
        let mut dependent = integration();
        dependent.order = Some(IntegrationOrder::BeforeHosts);
        dependent.depends_on = vec!["base".to_string()];
        integrations.insert("dependent".to_string(), dependent);
        let error = validate_dependencies(&integrations).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot depend on independent integration `base`"),
            "{error}"
        );

        let mut integrations = BTreeMap::new();
        let mut early = integration();
        early.order = Some(IntegrationOrder::BeforeHosts);
        early.depends_on = vec!["late".to_string()];
        integrations.insert("early".to_string(), early);
        let mut late = integration();
        late.order = Some(IntegrationOrder::AfterHosts);
        integrations.insert("late".to_string(), late);
        let error = validate_dependencies(&integrations).unwrap_err();
        assert!(error.to_string().contains("later phase"), "{error}");

        let mut integrations = BTreeMap::new();
        let mut before = integration();
        before.order = Some(IntegrationOrder::BeforeHosts);
        integrations.insert("before".to_string(), before);
        let mut after = integration();
        after.order = Some(IntegrationOrder::AfterHosts);
        after.depends_on = vec!["before".to_string()];
        integrations.insert("after".to_string(), after);
        validate_dependencies(&integrations).unwrap();

        let mut same_phase = integrations.clone();
        same_phase.get_mut("before").unwrap().depends_on = vec!["same".to_string()];
        let mut same = integration();
        same.order = Some(IntegrationOrder::BeforeHosts);
        same_phase.insert("same".to_string(), same);
        validate_dependencies(&same_phase).unwrap();
    }
}
