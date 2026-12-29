//! Desired-state validation against a provider handshake (ADR-088).
//!
//! The provider describes its kinds and their attribute schemas; the core owns
//! the declaration document. Duplicate keys, contradictory tombstones,
//! undeclared kinds and invalid attributes all fail here, before observe or
//! plan, with paths that point at the offending entry.

use std::collections::BTreeMap;

use nod_domain::desired::{DeriveRule, Desired};
use nod_domain::errors::NodError;
use nod_domain::provider::{DesiredResource, Handshake, KindDescriptor};

use crate::provider_settings::schema_validation_errors;
use crate::use_cases::derive::Derived;

/// Validates the static desired document against the handshake.
///
/// Derived resources that need observed members are validated after expansion
/// in [`validate_derived`]; their source and template kinds are checked here
/// so an undeclared kind fails before observe.
pub fn validate_desired(handshake: &Handshake, desired: &Desired) -> Result<(), NodError> {
    let kinds = KindIndex::new(handshake);

    let mut resources_seen: BTreeMap<(String, String), String> = BTreeMap::new();
    for (index, resource) in desired.resources.iter().enumerate() {
        let label = format!(
            "desired.resources[{index}] ({}/{})",
            resource.kind, resource.id
        );
        if let Some(previous) =
            resources_seen.insert((resource.kind.clone(), resource.id.clone()), label.clone())
        {
            return Err(NodError::config(format!(
                "{label} is declared more than once (already declared at {previous})"
            )));
        }
        kinds.require(&resource.kind, &label)?;
    }
    let mut absent_seen: BTreeMap<(String, String), String> = BTreeMap::new();
    for (index, resource) in desired.absent.iter().enumerate() {
        let label = format!(
            "desired.absent[{index}] ({}/{})",
            resource.kind, resource.id
        );
        if let Some(previous) = resources_seen.get(&(resource.kind.clone(), resource.id.clone())) {
            return Err(NodError::config(format!(
                "{label} is declared in both resources and absent (already declared at {previous})"
            )));
        }
        if let Some(previous) =
            absent_seen.insert((resource.kind.clone(), resource.id.clone()), label.clone())
        {
            return Err(NodError::config(format!(
                "{label} is declared more than once (already declared at {previous})"
            )));
        }
        kinds.require(&resource.kind, &label)?;
    }

    for (index, rule) in desired.derive.iter().enumerate() {
        let label = format!("desired.derive[{index}] (`{}`)", rule.id);
        kinds.require(&rule.from.kind, &format!("{label} source"))?;
        kinds.require(&rule.template.kind, &format!("{label} template"))?;
    }

    for (index, resource) in desired.resources.iter().enumerate() {
        let label = format!(
            "desired.resources[{index}] ({}/{})",
            resource.kind, resource.id
        );
        validate_resource_attributes(&kinds, resource, &label)?;
    }
    for (index, resource) in desired.absent.iter().enumerate() {
        let label = format!(
            "desired.absent[{index}] ({}/{})",
            resource.kind, resource.id
        );
        validate_resource_attributes(&kinds, resource, &label)?;
    }
    Ok(())
}

/// Rejects one resource claimed by two integrations at declaration validation.
///
/// A resource `(kind, id)` in one integration's `resources` or `absent`, or a
/// statically named derivation template, may not also be claimed by another
/// integration: two declarations would fight over the same object and the
/// ownership record could not say which one owns it.
pub fn validate_declarations(declarations: &[(String, Desired)]) -> Result<(), NodError> {
    let mut claims: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    let mut claim =
        |integration: &str, kind: &str, id: &str, source: &str| -> Result<(), NodError> {
            let key = (kind.to_string(), id.to_string());
            let label = format!("integration `{integration}` ({source})");
            if let Some((owner, owner_label)) = claims.get(&key) {
                if owner != integration {
                    return Err(NodError::config(format!(
                        "resource {kind}:{id} is declared by both {owner_label} and {label}"
                    )));
                }
                return Ok(());
            }
            claims.insert(key, (integration.to_string(), label));
            Ok(())
        };

    for (integration, desired) in declarations {
        for resource in &desired.resources {
            claim(integration, &resource.kind, &resource.id, "resources")?;
        }
        for resource in &desired.absent {
            claim(integration, &resource.kind, &resource.id, "absent")?;
        }
        for rule in &desired.derive {
            // A template id with `{member}` is only known after observation;
            // a literal template id is statically visible now.
            if !rule.template.id.contains("{member}") {
                claim(
                    integration,
                    &rule.template.kind,
                    &rule.template.id,
                    &format!("derive `{}` template", rule.id),
                )?;
            }
        }
    }
    Ok(())
}

/// Validates the resources produced by derivation after `{member}` expansion.
pub fn validate_derived(
    handshake: &Handshake,
    desired: &Desired,
    derived: &[Derived],
) -> Result<(), NodError> {
    let kinds = KindIndex::new(handshake);
    for entry in derived {
        let rule_index = desired
            .derive
            .iter()
            .position(|rule: &DeriveRule| rule.id == entry.rule)
            .unwrap_or(0);
        let label = format!(
            "desired.derive[{rule_index}] (`{}`, {}/{})",
            entry.rule, entry.resource.kind, entry.resource.id
        );
        kinds.require(&entry.resource.kind, &label)?;
        validate_resource_attributes(&kinds, &entry.resource, &label)?;
    }
    Ok(())
}

struct KindIndex<'a> {
    descriptors: BTreeMap<&'a str, &'a KindDescriptor>,
    enforced: bool,
}

impl<'a> KindIndex<'a> {
    fn new(handshake: &'a Handshake) -> Self {
        Self {
            descriptors: handshake
                .kinds
                .iter()
                .map(|kind| (kind.id.as_str(), kind))
                .collect(),
            enforced: !handshake.kinds.is_empty(),
        }
    }

    fn require(&self, kind: &str, label: &str) -> Result<(), NodError> {
        if self.enforced && !self.descriptors.contains_key(kind) {
            let declared: Vec<&str> = self.descriptors.keys().copied().collect();
            return Err(NodError::config(format!(
                "{label} uses kind `{kind}`, which the provider does not declare (declared: [{}])",
                declared.join(", ")
            )));
        }
        Ok(())
    }
}

fn validate_resource_attributes(
    kinds: &KindIndex<'_>,
    resource: &DesiredResource,
    label: &str,
) -> Result<(), NodError> {
    let Some(descriptor) = kinds.descriptors.get(resource.kind.as_str()) else {
        return Ok(());
    };
    if descriptor.attributes_schema.is_null()
        || descriptor
            .attributes_schema
            .as_object()
            .is_some_and(|object| object.is_empty())
    {
        return Ok(());
    }
    let empty = serde_json::json!({});
    let attributes = if resource.attributes.is_null() {
        &empty
    } else {
        &resource.attributes
    };
    let prefix = format!("{label}.attributes");
    let errors = schema_validation_errors(
        &descriptor.attributes_schema,
        attributes,
        &prefix,
        &format!("attributes_schema for kind `{}`", resource.kind),
    )?;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(NodError::config(format!(
            "invalid desired state: {}",
            errors.join("; ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::desired::{Source, Template};
    use nod_domain::provider::{KindDescriptor, OwnershipMode};
    use serde_json::json;

    fn handshake(kinds: Vec<KindDescriptor>) -> Handshake {
        Handshake {
            provider: "fake".to_string(),
            version: "0.1.0".to_string(),
            protocol: 2,
            kinds,
            operations: Vec::new(),
            required_permissions: Vec::new(),
            ownership: OwnershipMode::Marker,
            settings_schema: json!({}),
        }
    }

    fn kind(id: &str, schema: serde_json::Value) -> KindDescriptor {
        KindDescriptor {
            id: id.to_string(),
            description: String::new(),
            attributes_schema: schema,
        }
    }

    fn resource(kind: &str, id: &str, attributes: serde_json::Value) -> DesiredResource {
        DesiredResource {
            kind: kind.to_string(),
            id: id.to_string(),
            attributes,
        }
    }

    fn desired_with(resources: Vec<DesiredResource>) -> Desired {
        Desired {
            resources,
            absent: Vec::new(),
            derive: Vec::new(),
        }
    }

    #[test]
    fn duplicate_resources_and_absent_entries_are_config_errors() {
        let handshake = handshake(vec![]);
        let duplicate = desired_with(vec![
            resource("dns.record", "a", json!({})),
            resource("dns.record", "a", json!({})),
        ]);
        let error = validate_desired(&handshake, &duplicate).unwrap_err();
        assert!(error.to_string().contains("more than once"), "{error}");

        let mut absent = desired_with(vec![]);
        absent.absent = vec![
            resource("dns.record", "old", json!({})),
            resource("dns.record", "old", json!({})),
        ];
        let error = validate_desired(&handshake, &absent).unwrap_err();
        assert!(error.to_string().contains("more than once"), "{error}");
    }

    #[test]
    fn a_resource_in_both_resources_and_absent_is_a_config_error() {
        let handshake = handshake(vec![]);
        let mut desired = desired_with(vec![resource("dns.record", "a", json!({}))]);
        desired.absent = vec![resource("dns.record", "a", json!({}))];
        let error = validate_desired(&handshake, &desired).unwrap_err();
        assert!(
            error.to_string().contains("both resources and absent"),
            "{error}"
        );
    }

    #[test]
    fn a_kind_outside_a_declared_handshake_is_rejected() {
        let handshake = handshake(vec![kind("dns.record", json!({}))]);
        let error = validate_desired(
            &handshake,
            &desired_with(vec![resource("mail.mailbox", "inbox", json!({}))]),
        )
        .unwrap_err();
        assert!(error.to_string().contains("mail.mailbox"), "{error}");

        let mut absent = desired_with(vec![]);
        absent.absent = vec![resource("mail.mailbox", "inbox", json!({}))];
        assert!(validate_desired(&handshake, &absent).is_err());

        let mut derived = desired_with(vec![]);
        derived.derive = vec![DeriveRule {
            id: "rule".to_string(),
            from: Source {
                kind: "other.group".to_string(),
                id: "g".to_string(),
                attribute: "members".to_string(),
            },
            template: Template {
                kind: "dns.record".to_string(),
                id: "{member}".to_string(),
                attributes: json!({}),
            },
            max_deletions: 0,
        }];
        let error = validate_desired(&handshake, &derived).unwrap_err();
        assert!(error.to_string().contains("other.group"), "{error}");

        derived.derive[0].from.kind = "dns.record".to_string();
        derived.derive[0].template.kind = "mail.mailbox".to_string();
        let error = validate_desired(&handshake, &derived).unwrap_err();
        assert!(error.to_string().contains("mail.mailbox"), "{error}");
    }

    #[test]
    fn an_open_provider_accepts_any_kind_but_still_rejects_duplicates() {
        let handshake = handshake(vec![]);
        validate_desired(
            &handshake,
            &desired_with(vec![resource("http.item", "one", json!({"value": "x"}))]),
        )
        .unwrap();
        let duplicate = desired_with(vec![
            resource("http.item", "one", json!({})),
            resource("http.item", "one", json!({})),
        ]);
        assert!(validate_desired(&handshake, &duplicate).is_err());
    }

    #[test]
    fn attributes_are_validated_against_the_kind_schema_with_a_path() {
        let schema = json!({
            "type": "object",
            "properties": {
                "ttl": {"type": "integer", "minimum": 1},
                "type": {"type": "string"}
            }
        });
        let handshake = handshake(vec![kind("dns.record", schema)]);
        let error = validate_desired(
            &handshake,
            &desired_with(vec![resource(
                "dns.record",
                "A:www",
                json!({"type": "A", "ttl": 0}),
            )]),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("desired.resources[0] (dns.record/A:www).attributes/ttl"),
            "{message}"
        );

        // An omitted attribute object validates as `{}` (no required keys).
        validate_desired(
            &handshake,
            &desired_with(vec![resource("dns.record", "A:x", serde_json::Value::Null)]),
        )
        .unwrap();
    }

    #[test]
    fn derived_resources_are_validated_after_placeholder_expansion() {
        let schema = json!({
            "type": "object",
            "properties": {"description": {"type": "string"}}
        });
        let handshake = handshake(vec![
            kind("authentik.group", json!({})),
            kind("openclaw.instance", schema),
        ]);
        let mut desired = desired_with(vec![]);
        desired.derive = vec![DeriveRule {
            id: "per-member".to_string(),
            from: Source {
                kind: "authentik.group".to_string(),
                id: "ai".to_string(),
                attribute: "users".to_string(),
            },
            template: Template {
                kind: "openclaw.instance".to_string(),
                id: "app-{member}".to_string(),
                attributes: json!({"description": "{member}"}),
            },
            max_deletions: 0,
        }];
        validate_desired(&handshake, &desired).unwrap();

        let derived = vec![Derived {
            resource: resource(
                "openclaw.instance",
                "app-ada",
                json!({"description": "ada"}),
            ),
            rule: "per-member".to_string(),
            member: "ada".to_string(),
        }];
        validate_derived(&handshake, &desired, &derived).unwrap();

        let bad = vec![Derived {
            resource: resource("openclaw.instance", "app-ada", json!({"description": 7})),
            rule: "per-member".to_string(),
            member: "ada".to_string(),
        }];
        let error = validate_derived(&handshake, &desired, &bad).unwrap_err();
        assert!(
            error.to_string().contains(
                "desired.derive[0] (`per-member`, openclaw.instance/app-ada).attributes/description"
            ),
            "{error}"
        );
    }

    #[test]
    fn duplicate_resource_ownership_across_integrations_is_rejected() {
        let first = Desired {
            resources: vec![resource("dns.record", "A:www", json!({}))],
            absent: Vec::new(),
            derive: Vec::new(),
        };
        let second = Desired {
            resources: Vec::new(),
            absent: vec![resource("dns.record", "A:www", json!({}))],
            derive: Vec::new(),
        };
        let error = validate_declarations(&[
            ("cloudflare-prod".to_string(), first),
            ("cloudflare-staging".to_string(), second),
        ])
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("cloudflare-prod") && message.contains("cloudflare-staging"),
            "{message}"
        );
        assert!(message.contains("dns.record:A:www"), "{message}");
    }

    #[test]
    fn a_static_derived_template_colliding_with_another_integration_is_rejected() {
        let mut request = desired_with(vec![]);
        request.derive = vec![DeriveRule {
            id: "fixed".to_string(),
            from: Source {
                kind: "authentik.group".to_string(),
                id: "ai".to_string(),
                attribute: "users".to_string(),
            },
            template: Template {
                kind: "openclaw.instance".to_string(),
                id: "shared".to_string(),
                attributes: json!({}),
            },
            max_deletions: 0,
        }];
        let static_claim = desired_with(vec![resource("openclaw.instance", "shared", json!({}))]);
        let error = validate_declarations(&[
            ("first".to_string(), request),
            ("second".to_string(), static_claim),
        ])
        .unwrap_err();
        assert!(error.to_string().contains("first"), "{error}");
        assert!(error.to_string().contains("second"), "{error}");

        // A `{member}` template is not statically visible and is allowed until
        // runtime expansion detects an actual collision.
        let mut dynamic = desired_with(vec![]);
        dynamic.derive = vec![DeriveRule {
            id: "per-member".to_string(),
            from: Source {
                kind: "authentik.group".to_string(),
                id: "ai".to_string(),
                attribute: "users".to_string(),
            },
            template: Template {
                kind: "openclaw.instance".to_string(),
                id: "app-{member}".to_string(),
                attributes: json!({}),
            },
            max_deletions: 0,
        }];
        validate_declarations(&[
            ("first".to_string(), dynamic),
            (
                "second".to_string(),
                desired_with(vec![resource("openclaw.instance", "app-ada", json!({}))]),
            ),
        ])
        .unwrap();
    }
}
