//! Open topology/inventory renderer registry (ADR-020).
//!
//! Built-in renderers live here as adapters; the domain carries only pure
//! topology data. Additional formats can be registered by id.

use std::collections::{BTreeMap, BTreeSet};

use nod_domain::errors::NodError;
use nod_domain::ports::topology_renderer::TopologyRendererPort;
use nod_domain::topology::{FleetTopology, FormatId};

type Renderer = fn(&FleetTopology) -> String;

/// Registry of topology/inventory output renderers keyed by open format id.
pub struct TopologyRendererRegistry {
    renderers: BTreeMap<String, Renderer>,
}

impl TopologyRendererRegistry {
    /// Builds the registry with the built-in formats.
    pub fn new() -> Self {
        let mut registry = Self {
            renderers: BTreeMap::new(),
        };
        registry
            .register("mermaid", render_mermaid)
            .expect("unique builtin format");
        registry
            .register("dot", render_dot)
            .expect("unique builtin format");
        registry
            .register("json", render_json)
            .expect("unique builtin format");
        registry
            .register("ansible", render_ansible)
            .expect("unique builtin format");
        registry
            .register("prometheus", render_prometheus)
            .expect("unique builtin format");
        registry
    }

    /// Registers one renderer by format id.
    pub fn register(&mut self, id: impl AsRef<str>, renderer: Renderer) -> Result<(), NodError> {
        let id = FormatId::parse(id.as_ref())?;
        if self.renderers.contains_key(id.as_str()) {
            return Err(NodError::config(format!(
                "format `{id}` is already registered"
            )));
        }
        self.renderers.insert(id.as_str().to_string(), renderer);
        Ok(())
    }
}

impl Default for TopologyRendererRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TopologyRendererPort for TopologyRendererRegistry {
    fn render(&self, format: &FormatId, topology: &FleetTopology) -> Result<String, NodError> {
        let renderer = self.renderers.get(format.as_str()).ok_or_else(|| {
            NodError::config(format!(
                "unknown format '{}' (registered: {})",
                format,
                self.formats().join(", ")
            ))
        })?;
        Ok(renderer(topology))
    }

    fn formats(&self) -> Vec<String> {
        self.renderers.keys().cloned().collect()
    }
}

fn render_json(topology: &FleetTopology) -> String {
    serde_json::to_string_pretty(topology).unwrap_or_else(|_| "{}".to_string())
}

fn render_mermaid(topology: &FleetTopology) -> String {
    let mut out = String::from("graph TD\n");
    out.push_str("  subgraph Fleet[\"NixOS Fleet\"]\n");
    for n in &topology.nodes {
        let role_label = if n.roles.is_empty() {
            "node".to_string()
        } else {
            n.roles.join(", ")
        };
        let arch_label = n.system.as_deref().unwrap_or("unknown");
        out.push_str(&format!(
            "    {}[\"{}\n<i>roles: {} | arch: {}</i>\"]\n",
            n.name, n.name, role_label, arch_label
        ));
    }
    out.push_str("  end\n");
    let mut roles: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for n in &topology.nodes {
        for r in &n.roles {
            roles.entry(r.as_str()).or_default().push(&n.name);
        }
    }
    for (role, members) in roles {
        out.push_str(&format!("  subgraph Role_{}[\"Role: {}\"]\n", role, role));
        for m in members {
            out.push_str(&format!("    {}\n", m));
        }
        out.push_str("  end\n");
    }
    out
}

fn render_dot(topology: &FleetTopology) -> String {
    let mut out = String::from("digraph FleetTopology {\n");
    out.push_str("  rankdir=LR;\n");
    out.push_str("  node [shape=box, style=\"rounded,filled\", fillcolor=\"#f0f4f8\", fontname=\"Helvetica\"];\n");
    for n in &topology.nodes {
        let roles = if n.roles.is_empty() {
            "-".to_string()
        } else {
            n.roles.join(", ")
        };
        let label = format!("{}\n({})\nroles: {}", n.name, n.target_host, roles);
        out.push_str(&format!("  \"{}\" [label=\"{}\"];\n", n.name, label));
    }
    out.push_str("}\n");
    out
}

fn render_ansible(topology: &FleetTopology) -> String {
    let mut all_hosts = BTreeMap::new();
    let mut by_role: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut by_tag: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for n in &topology.nodes {
        let mut host_vars = BTreeMap::new();
        host_vars.insert("ansible_host", n.target_host.clone());
        if let Some(ref system) = n.system {
            host_vars.insert("nix_system", system.clone());
        }
        all_hosts.insert(n.name.clone(), host_vars);
        for role in &n.roles {
            by_role
                .entry(role.clone())
                .or_default()
                .insert(n.name.clone());
        }
        for tag in &n.tags {
            by_tag
                .entry(tag.clone())
                .or_default()
                .insert(n.name.clone());
        }
    }
    let mut out = String::from("---\nall:\n  hosts:\n");
    for (name, vars) in all_hosts {
        out.push_str(&format!("    {}:\n", name));
        for (key, value) in vars {
            out.push_str(&format!("      {}: \"{}\"\n", key, value));
        }
    }
    if !by_role.is_empty() || !by_tag.is_empty() {
        out.push_str("  children:\n");
        for (role, hosts) in by_role {
            out.push_str(&format!("    role_{}:\n      hosts:\n", role));
            for host in hosts {
                out.push_str(&format!("        {}:\n", host));
            }
        }
        for (tag, hosts) in by_tag {
            out.push_str(&format!("    tag_{}:\n      hosts:\n", tag));
            for host in hosts {
                out.push_str(&format!("        {}:\n", host));
            }
        }
    }
    out
}

fn render_prometheus(topology: &FleetTopology) -> String {
    #[derive(Serialize)]
    struct PromTargetGroup {
        targets: Vec<String>,
        labels: BTreeMap<String, String>,
    }
    use serde::Serialize;
    let groups: Vec<PromTargetGroup> = topology
        .nodes
        .iter()
        .map(|n| {
            let mut labels = BTreeMap::new();
            labels.insert("instance".to_string(), n.name.clone());
            if !n.roles.is_empty() {
                labels.insert("roles".to_string(), n.roles.join(","));
            }
            if let Some(ref system) = n.system {
                labels.insert("arch".to_string(), system.clone());
            }
            if !n.tags.is_empty() {
                labels.insert("tags".to_string(), n.tags.join(","));
            }
            let target_addr = if n.target_host.contains(':') {
                n.target_host.clone()
            } else {
                format!("{}:9100", n.target_host)
            };
            PromTargetGroup {
                targets: vec![target_addr],
                labels,
            }
        })
        .collect();
    serde_json::to_string_pretty(&groups).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::topology::FleetNode;

    fn topology() -> FleetTopology {
        FleetTopology {
            nodes: vec![FleetNode {
                name: "yorke".to_string(),
                target_host: "10.0.0.1".to_string(),
                tags: vec!["core".to_string()],
                roles: vec!["server".to_string()],
                system: Some("x86_64-linux".to_string()),
                is_self: false,
            }],
            flake_uri: ".".to_string(),
        }
    }

    #[test]
    fn builtin_renderers_produce_their_formats() {
        let registry = TopologyRendererRegistry::new();
        let topo = topology();
        let mermaid = registry
            .render(&FormatId::parse("mermaid").unwrap(), &topo)
            .unwrap();
        assert!(mermaid.contains("graph TD"));
        assert!(mermaid.contains("yorke"));
        let dot = registry
            .render(&FormatId::parse("dot").unwrap(), &topo)
            .unwrap();
        assert!(dot.contains("digraph FleetTopology"));
        let ansible = registry
            .render(&FormatId::parse("ansible").unwrap(), &topo)
            .unwrap();
        assert!(ansible.contains("role_server:"));
        let prom = registry
            .render(&FormatId::parse("prometheus").unwrap(), &topo)
            .unwrap();
        assert!(prom.contains("10.0.0.1:9100"));
    }

    #[test]
    fn unknown_format_is_a_typed_config_error_and_registry_extends() {
        let mut registry = TopologyRendererRegistry::new();
        let error = registry
            .render(&FormatId::parse("missing").unwrap(), &topology())
            .unwrap_err();
        assert!(matches!(error, NodError::Config { .. }));
        registry
            .register("custom", |topo| format!("custom:{}", topo.nodes.len()))
            .unwrap();
        assert_eq!(
            registry
                .render(&FormatId::parse("custom").unwrap(), &topology())
                .unwrap(),
            "custom:1"
        );
    }
}
