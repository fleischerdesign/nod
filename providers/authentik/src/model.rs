//! Pure mapping and planning for the Authentik groups provider.
//!
//! The protocol and the HTTP client are I/O; this module is neither. It maps
//! Authentik groups to nod resources and computes the plan, so the rules can be
//! tested without a token, an instance or a network.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Resource kind for an Authentik group.
pub const KIND_GROUP: &str = "authentik.group";

/// Resource kind for an Authentik user.
pub const KIND_USER: &str = "authentik.user";

/// Resource kind for an Authentik application.
///
/// An application has no free-form field, so it never carries a marker: the
/// core owns it through its record (ADR-037) and the provider always reports
/// `owned: false` here.
pub const KIND_APPLICATION: &str = "authentik.application";

/// Resource kind for an Authentik proxy provider.
///
/// The kind names the family and the variant (`authentik.provider.proxy`), so
/// the other provider types can join as `authentik.provider.oauth2` and so on.
/// A provider has no free-form field either; the core's record owns it.
pub const KIND_PROVIDER_PROXY: &str = "authentik.provider.proxy";

/// Resource kind for an Authentik OAuth2 provider.
///
/// The client secret is never part of the resource: it is write-only and read
/// from `client_secret_env` on create (ADR-043).
pub const KIND_PROVIDER_OAUTH2: &str = "authentik.provider.oauth2";

/// Resource kind for an Authentik outpost.
///
/// The outpost is what serves a provider; its `providers` list is the reason a
/// provider migration cannot stand alone (ADR-041). It has no free-form field
/// either; the core's record owns it.
pub const KIND_OUTPOST: &str = "authentik.outpost";

/// Resource kind for a certificate/key pair.
///
/// The material is write-only (`certificate_env`, `private_key_env`) and the
/// object is immutable: rotation declares a new pair and moves the providers
/// onto it (ADR-044). An observation therefore carries only its facts.
pub const KIND_CERTIFICATE_KEYPAIR: &str = "authentik.certificatekeypair";

/// Resource kind for a custom OAuth2 scope mapping.
///
/// Authentik's built-in mappings carry a `managed` key and are not resources: a
/// declaration references them by key (`openid`, `email`, …) and never creates
/// them. This kind covers the mappings an endpoint adds beside them (ADR-046).
pub const KIND_SCOPE_MAPPING: &str = "authentik.scope_mapping";

/// A user as the group serializer's `users_obj` returns it.
#[derive(Debug, Clone, Deserialize)]
pub struct PartialUser {
    /// Login name; the provider's membership identifier.
    pub username: String,
}

/// A group as Authentik returns it.
#[derive(Debug, Clone, Deserialize)]
pub struct Group {
    /// Authentik's UUID primary key; used by `adopt` and `apply` to address the object.
    pub pk: String,
    /// Unique group name; the provider's stable id.
    pub name: String,
    /// Whether members become superusers.
    #[serde(default)]
    pub is_superuser: bool,
    /// Free-form attributes; the ownership marker and the description live here.
    #[serde(default)]
    pub attributes: Value,
    /// Current members as partial users, including usernames.
    #[serde(default)]
    pub users_obj: Vec<PartialUser>,
}

/// The ownership marker, configured per provider instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    /// Attribute key, e.g. `nod`.
    pub key: String,
    /// Attribute value, e.g. `owned`.
    pub value: String,
}

impl Marker {
    /// Whether `attributes` carries this marker.
    pub fn matches_attributes(&self, attributes: &Value) -> bool {
        attributes.get(&self.key).and_then(Value::as_str) == Some(self.value.as_str())
    }

    /// Whether `group` carries this marker.
    pub fn matches(&self, group: &Group) -> bool {
        self.matches_attributes(&group.attributes)
    }

    /// Returns a copy of `attributes` with the marker set, preserving the rest.
    ///
    /// Adoption writes the marker and nothing else: a group's description,
    /// its free-form attributes and its superuser flag stay as they are.
    pub fn stamp(&self, attributes: &Value) -> Value {
        let mut object = attributes.as_object().cloned().unwrap_or_default();
        object.insert(self.key.clone(), Value::String(self.value.clone()));
        Value::Object(object)
    }
}

/// A nod resource, as the protocol defines it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Resource {
    /// Resource kind, e.g. `authentik.group`.
    pub kind: String,
    /// Provider-scoped identifier; the group name.
    pub id: String,
    /// Provider-specific attributes.
    #[serde(default)]
    pub attributes: Value,
}

/// An observed resource.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObservedResource {
    /// Resource kind.
    pub kind: String,
    /// Provider-scoped identifier.
    pub id: String,
    /// Provider-specific attributes.
    #[serde(default)]
    pub attributes: Value,
    /// Whether the fleet owns it.
    #[serde(default)]
    pub owned: bool,
}

/// One proposed change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    /// `create`, `update` or `delete`.
    pub kind: String,
    /// Whether the fleet owns the target.
    pub owned: bool,
    /// Whether the change removes something.
    pub destructive: bool,
    /// The resource the change addresses.
    pub resource: Resource,
    /// Observed state the core expects before mutation (protocol v2).
    #[serde(default)]
    pub expected: Option<ObservedResource>,
}

/// Maps a group to the resource the core sees.
///
/// The name is the id; `is_superuser`, the description and the member
/// usernames are the attributes. The ownership marker and any other free-form
/// attribute stay out of the comparison, so a marker write never looks like a
/// desired-state change.
pub fn to_resource(group: &Group, marker: &Marker) -> ObservedResource {
    let description = group
        .attributes
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut users: Vec<&str> = group
        .users_obj
        .iter()
        .map(|user| user.username.as_str())
        .collect();
    users.sort_unstable();

    ObservedResource {
        kind: KIND_GROUP.to_string(),
        id: group.name.clone(),
        attributes: json!({
            "is_superuser": group.is_superuser,
            "description": description,
            "users": users,
        }),
        owned: marker.matches(group),
    }
}

/// The enabled group bindings that grant access to `target`, by group name.
///
/// Only enabled group bindings count: a user or policy binding is a different
/// decision, and a disabled binding grants nothing. Sorted, so a comparison
/// against a declaration is stable.
pub fn access_groups(
    bindings: &[crate::api::Binding],
    target: &str,
    groups: &[Group],
) -> Vec<String> {
    let mut names: Vec<&str> = bindings
        .iter()
        .filter(|binding| binding.target.as_deref() == Some(target))
        .filter(|binding| binding.enabled)
        .filter(|binding| {
            binding.group.is_some() && binding.user.is_none() && binding.policy.is_none()
        })
        .filter_map(|binding| {
            let pk = binding.group.as_deref()?;
            groups
                .iter()
                .find(|group| group.pk == pk)
                .map(|group| group.name.as_str())
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names.into_iter().map(str::to_string).collect()
}

/// Maps an application to the resource the core sees.
///
/// The slug is the id; the display name, the provider's *name* (never its pk),
/// the launch URL, the tile metadata and the groups that grant access are the
/// attributes. A declaration can therefore name a provider and its audience the
/// way a human knows them.
pub fn application_resource(
    app: &crate::api::Application,
    access_groups: Vec<String>,
) -> ObservedResource {
    ObservedResource {
        kind: KIND_APPLICATION.to_string(),
        id: app.slug.clone(),
        attributes: json!({
            "name": app.name,
            "provider": app
                .provider_obj
                .as_ref()
                .map(|provider| provider.name.clone())
                .unwrap_or_default(),
            "meta_launch_url": app.meta_launch_url,
            "meta_description": app.meta_description,
            "meta_publisher": app.meta_publisher,
            "open_in_new_tab": app.open_in_new_tab,
            "policy_engine_mode": app.policy_engine_mode,
            "group": app.group,
            "meta_hide": app.meta_hide,
            "access_groups": access_groups,
        }),
        owned: false,
    }
}

/// Maps an OAuth2 provider to the resource the core sees.
///
/// The name is the id; flows are slugs, scopes are the managed keys
/// (`openid`, `email`, …), redirect URIs are plain strings. The client secret
/// is absent by construction — the API returns it, the resource must not.
///
/// The signing key is a name, resolved against the visible keypairs. A pk that
/// names none (Authentik's managed internal certificate) is omitted rather than
/// invented, so a declaration that names a keypair plans exactly one update
/// onto it (ADR-044).
pub fn oauth2_provider_resource(
    provider: &crate::api::OAuth2Provider,
    flows: &[crate::api::Flow],
    scopes: &[crate::api::ScopeMapping],
    keys: &[crate::api::CertificateKeyPair],
) -> ObservedResource {
    let slug = |pk: &Option<String>| {
        pk.as_deref()
            .and_then(|pk| flows.iter().find(|flow| flow.pk == pk))
            .map(|flow| flow.slug.clone())
            .unwrap_or_default()
    };
    let mut mappings: Vec<String> = provider
        .property_mappings
        .iter()
        .map(|pk| {
            scopes
                .iter()
                .find(|mapping| &mapping.pk == pk)
                .map(|mapping| {
                    mapping
                        .managed
                        .as_deref()
                        .and_then(|managed| {
                            managed.strip_prefix("goauthentik.io/providers/oauth2/scope-")
                        })
                        .map(str::to_string)
                        .unwrap_or_else(|| mapping.name.clone())
                })
                .unwrap_or_default()
        })
        .collect();
    mappings.sort_unstable();

    let mut attributes = json!({
        "client_id": provider.client_id,
        "authorization_flow": slug(&provider.authorization_flow),
        "invalidation_flow": slug(&provider.invalidation_flow),
        "redirect_uris": provider.redirect_uris.iter().map(|uri| uri.url.clone()).collect::<Vec<_>>(),
        "sub_mode": provider.sub_mode,
        "include_claims_in_id_token": provider.include_claims_in_id_token,
        "grant_types": provider.grant_types,
        "access_token_validity": provider.access_token_validity,
        "property_mappings": mappings,
    });
    if let Some(pk) = provider.signing_key.as_deref() {
        if let Some(key) = keys.iter().find(|key| key.pk == pk) {
            attributes["signing_key"] = json!(key.name);
        }
    }

    ObservedResource {
        kind: KIND_PROVIDER_OAUTH2.to_string(),
        id: provider.name.clone(),
        attributes,
        owned: false,
    }
}

/// Maps a scope mapping to the resource the core sees.
///
/// The name is the id; the scope it grants and the expression that builds the
/// claims are the attributes. A built-in mapping has no declaration and is never
/// mapped here (ADR-046).
pub fn scope_mapping_resource(mapping: &crate::api::ScopeMapping) -> ObservedResource {
    ObservedResource {
        kind: KIND_SCOPE_MAPPING.to_string(),
        id: mapping.name.clone(),
        attributes: json!({
            "scope_name": mapping.scope_name,
            "expression": mapping.expression,
            "description": mapping.description,
        }),
        owned: false,
    }
}

/// Maps a certificate/key pair to the resource the core sees.
///
/// The name is the id. The material is write-only, so the observation carries
/// only what the API reports about it: the key algorithm and the certificate's
/// SHA-256 fingerprint. Nothing here can drift — a declaration sets inputs, and
/// inputs are not compared (ADR-044).
pub fn certificate_keypair_resource(
    pair: &crate::api::CertificateKeyPair,
) -> ObservedResource {
    ObservedResource {
        kind: KIND_CERTIFICATE_KEYPAIR.to_string(),
        id: pair.name.clone(),
        attributes: json!({
            "key_type": pair.key_type,
            "fingerprint_sha256": pair.fingerprint_sha256,
        }),
        owned: false,
    }
}

/// Maps an outpost to the resource the core sees.
///
/// The name is the id; the type, the provider names and the three host keys of
/// the config are the attributes. The provider list is sorted, so a comparison
/// against a declaration is stable.
pub fn outpost_resource(
    outpost: &crate::api::Outpost,
    providers: &[crate::api::ProviderSummary],
) -> ObservedResource {
    let mut names: Vec<&str> = outpost
        .providers
        .iter()
        .filter_map(|pk| {
            providers
                .iter()
                .find(|provider| provider.pk == *pk)
                .map(|provider| provider.name.as_str())
        })
        .collect();
    names.sort_unstable();

    let config = outpost.config.as_object();
    let host = |key: &str| {
        config
            .and_then(|config| config.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };

    ObservedResource {
        kind: KIND_OUTPOST.to_string(),
        id: outpost.name.clone(),
        attributes: json!({
            "type": outpost.kind,
            "providers": names,
            "config": {
                "authentik_host": host("authentik_host"),
                "authentik_host_browser": host("authentik_host_browser"),
                "authentik_host_insecure": host("authentik_host_insecure"),
            },
        }),
        owned: false,
    }
}

/// Maps a proxy provider to the resource the core sees.
///
/// The name is the id; the mode, the hosts and the two flow *slugs* are the
/// attributes. A declaration names flows by slug, never by uuid.
pub fn proxy_provider_resource(
    provider: &crate::api::ProxyProvider,
    flows: &[crate::api::Flow],
) -> ObservedResource {
    let slug = |pk: &Option<String>| {
        pk.as_deref()
            .and_then(|pk| flows.iter().find(|flow| flow.pk == pk))
            .map(|flow| flow.slug.clone())
            .unwrap_or_default()
    };

    ObservedResource {
        kind: KIND_PROVIDER_PROXY.to_string(),
        id: provider.name.clone(),
        attributes: json!({
            "mode": provider.mode,
            "external_host": provider.external_host,
            "cookie_domain": provider.cookie_domain,
            "authorization_flow": slug(&provider.authorization_flow),
            "invalidation_flow": slug(&provider.invalidation_flow),
        }),
        owned: false,
    }
}

/// Keys that name an input rather than describe state.
///
/// The secret locators are declared but never observed: `client_secret_env`
/// names a variable, `certificate_path` and `private_key_path` name files. A
/// keypair's material is a PEM document, so it travels as a file; an
/// EnvironmentFile is line-oriented and would tear it apart (ADR-044).
const WRITE_ONLY: [&str; 3] = ["client_secret_env", "certificate_path", "private_key_path"];

/// Whether the declaration asks for anything the observation does not show.
///
/// Only the keys the declaration names are compared. `members = null` in the
/// directory contract means membership stays UI-owned, so the declaration omits
/// `users`; a reconcile must then neither compare nor write it. An explicitly
/// empty `users: []` is a declaration and does remove every member.
fn differs(declared: &Value, observed: &Value) -> bool {
    match declared.as_object() {
        Some(want) => want.iter().any(|(key, value)| {
            !WRITE_ONLY.contains(&key.as_str()) && observed.get(key) != Some(value)
        }),
        None => declared != observed,
    }
}

/// Maps a user to the resource the core sees.
///
/// The username is the id; the display name and the e-mail are the attributes.
/// The marker lives in the user's free-form attributes. A user is a seed: the
/// plan never updates or deletes one, because credentials, profile edits and
/// the account itself belong to the person.
pub fn user_resource(user: &crate::api::User, marker: &Marker) -> ObservedResource {
    ObservedResource {
        kind: KIND_USER.to_string(),
        id: user.username.clone(),
        attributes: json!({
            "name": user.name,
            "email": user.email,
        }),
        owned: marker.matches_attributes(&user.attributes),
    }
}

/// Computes the plan from a declaration and an observation.
///
/// A foreign resource is never updated or deleted: adoption is an explicit
/// operation, not something a reconcile invents (ADR-032).
pub fn plan(desired: &[Resource], observed: &[ObservedResource]) -> Vec<Change> {
    let mut changes = Vec::new();

    // Users first: a group's membership can only resolve against a user that
    // exists. A user is a seed - created when missing, never updated, never
    // deleted.
    for want in desired.iter().filter(|resource| resource.kind == KIND_USER) {
        let exists = observed
            .iter()
            .any(|current| current.kind == want.kind && current.id == want.id);
        if !exists {
            changes.push(Change {
                kind: "create".to_string(),
                owned: true,
                destructive: false,
                resource: want.clone(),
                expected: None,
            });
        }
    }

    // Creations and updates run in dependency order: a provider before the
    // application that names it, a group before either. Deletions run in the
    // opposite order: an application before its provider, so the provider is
    // unreferenced when it goes.
    const CREATE_ORDER: [&str; 7] = [
        KIND_CERTIFICATE_KEYPAIR,
        KIND_SCOPE_MAPPING,
        KIND_GROUP,
        KIND_PROVIDER_PROXY,
        KIND_PROVIDER_OAUTH2,
        KIND_OUTPOST,
        KIND_APPLICATION,
    ];
    for kind in CREATE_ORDER {
        for want in desired
            .iter()
            .filter(|resource| resource.kind.as_str() == kind)
        {
            match observed
                .iter()
                .find(|current| current.kind == want.kind && current.id == want.id)
            {
                None => changes.push(Change {
                    kind: "create".to_string(),
                    owned: true,
                    destructive: false,
                    resource: want.clone(),
                    expected: None,
                }),
                Some(current) if !current.owned => {}
                Some(current) if differs(&want.attributes, &current.attributes) => {
                    changes.push(Change {
                        kind: "update".to_string(),
                        owned: true,
                        destructive: false,
                        resource: want.clone(),
                        expected: None,
                    })
                }
                Some(_) => {}
            }
        }
    }

    for kind in [
        KIND_APPLICATION,
        KIND_OUTPOST,
        KIND_PROVIDER_OAUTH2,
        KIND_PROVIDER_PROXY,
        KIND_GROUP,
        KIND_SCOPE_MAPPING,
        KIND_CERTIFICATE_KEYPAIR,
    ] {
        for current in observed
            .iter()
            .filter(|resource| resource.kind.as_str() == kind && resource.owned)
        {
            let declared = desired
                .iter()
                .any(|want| want.kind == current.kind && want.id == current.id);
            if !declared {
                changes.push(Change {
                    kind: "delete".to_string(),
                    owned: true,
                    destructive: true,
                    resource: Resource {
                        kind: current.kind.clone(),
                        id: current.id.clone(),
                        attributes: current.attributes.clone(),
                    },
                    expected: None,
                });
            }
        }
    }

    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker() -> Marker {
        Marker {
            key: "nod".to_string(),
            value: "owned".to_string(),
        }
    }

    fn group(name: &str, superuser: bool, attributes: Value) -> Group {
        Group {
            pk: format!("pk-{name}"),
            name: name.to_string(),
            is_superuser: superuser,
            attributes,
            users_obj: Vec::new(),
        }
    }

    fn resource(name: &str, superuser: bool) -> Resource {
        Resource {
            kind: KIND_GROUP.to_string(),
            id: name.to_string(),
            attributes: json!({
                "is_superuser": superuser,
                "description": "",
                "users": [],
            }),
        }
    }

    fn desired_user(username: &str) -> Resource {
        Resource {
            kind: KIND_USER.to_string(),
            id: username.to_string(),
            attributes: json!({ "name": "Display", "email": "display@example.test" }),
        }
    }

    fn api_user(username: &str, name: &str, email: &str, attributes: Value) -> crate::api::User {
        crate::api::User {
            pk: 7,
            username: username.to_string(),
            name: name.to_string(),
            email: email.to_string(),
            attributes,
        }
    }

    #[test]
    fn a_user_maps_username_to_id_and_profile_to_attributes() {
        let mapped = user_resource(
            &api_user("ada", "Ada", "ada@example.test", json!({ "nod": "owned" })),
            &marker(),
        );
        assert_eq!(mapped.kind, KIND_USER);
        assert_eq!(mapped.id, "ada");
        assert_eq!(
            mapped.attributes,
            json!({ "name": "Ada", "email": "ada@example.test" })
        );
        assert!(mapped.owned);
    }

    #[test]
    fn a_missing_user_is_created() {
        let changes = plan(&[desired_user("ada")], &[]);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "create");
        assert_eq!(changes[0].resource.kind, KIND_USER);
    }

    #[test]
    fn an_existing_user_is_never_updated() {
        let observed = vec![user_resource(
            &api_user(
                "ada",
                "Old name",
                "old@example.test",
                json!({ "nod": "owned" }),
            ),
            &marker(),
        )];
        assert!(
            plan(&[desired_user("ada")], &observed).is_empty(),
            "a user is a seed, not a managed profile"
        );
    }

    #[test]
    fn a_declared_user_that_was_created_at_runtime_is_left_alone() {
        // The declaration decides which accounts the fleet *creates*, never
        // which accounts may exist: an account made in the interface, by
        // enrollment or by an LDAP sync is foreign and is not re-created.
        let observed = vec![user_resource(
            &api_user("ada", "Ada", "ada@example.test", json!({})),
            &marker(),
        )];
        assert!(plan(&[desired_user("ada")], &observed).is_empty());
    }

    #[test]
    fn users_are_planned_before_groups() {
        let mut group = resource("media", false);
        group.attributes["users"] = json!(["ada"]);

        let changes = plan(&[group, desired_user("ada")], &[]);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].resource.kind, KIND_USER);
        assert_eq!(changes[1].resource.kind, KIND_GROUP);
    }

    #[test]
    fn the_marker_is_read_from_attributes() {
        assert!(marker().matches(&group("admins", false, json!({ "nod": "owned" }))));
        assert!(!marker().matches(&group("users", false, json!({ "other": "yes" }))));
        assert!(!marker().matches(&group("empty", false, json!({}))));
    }

    #[test]
    fn a_group_maps_name_to_id_and_superuser_to_attributes() {
        let mapped = to_resource(&group("admins", true, json!({})), &marker());
        assert_eq!(mapped.kind, KIND_GROUP);
        assert_eq!(mapped.id, "admins");
        assert_eq!(
            mapped.attributes,
            json!({ "is_superuser": true, "description": "", "users": [] })
        );
        assert!(!mapped.owned);
    }

    #[test]
    fn a_group_maps_description_and_members_sorted() {
        let mut group = group("admins", false, json!({ "description": "ops" }));
        group.users_obj = vec![
            PartialUser {
                username: "zoe".to_string(),
            },
            PartialUser {
                username: "ada".to_string(),
            },
        ];

        let mapped = to_resource(&group, &marker());
        assert_eq!(mapped.attributes["description"], json!("ops"));
        assert_eq!(mapped.attributes["users"], json!(["ada", "zoe"]));
    }

    #[test]
    fn a_missing_group_is_created() {
        let changes = plan(&[resource("admins", false)], &[]);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "create");
        assert!(changes[0].owned);
        assert!(!changes[0].destructive);
    }

    #[test]
    fn an_owned_group_with_different_attributes_is_updated() {
        let observed = vec![to_resource(
            &group("admins", false, json!({ "nod": "owned" })),
            &marker(),
        )];
        let changes = plan(&[resource("admins", true)], &observed);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "update");
    }

    #[test]
    fn an_owned_group_with_equal_attributes_is_unchanged() {
        let observed = vec![to_resource(
            &group("admins", true, json!({ "nod": "owned" })),
            &marker(),
        )];
        assert!(plan(&[resource("admins", true)], &observed).is_empty());
    }

    #[test]
    fn undeclared_membership_is_neither_compared_nor_written() {
        let mut current = group("media", false, json!({ "nod": "owned" }));
        current.users_obj = vec![PartialUser {
            username: "philipp".to_string(),
        }];
        let observed = vec![to_resource(&current, &marker())];

        // `members = null`: the declaration names no `users`, so a UI-owned
        // membership must not read as drift.
        let desired = vec![Resource {
            kind: KIND_GROUP.to_string(),
            id: "media".to_string(),
            attributes: json!({ "is_superuser": false, "description": "" }),
        }];
        assert!(plan(&desired, &observed).is_empty());
    }

    #[test]
    fn a_declared_empty_membership_removes_the_members() {
        let mut current = group("media", false, json!({ "nod": "owned" }));
        current.users_obj = vec![PartialUser {
            username: "philipp".to_string(),
        }];
        let observed = vec![to_resource(&current, &marker())];

        let desired = vec![Resource {
            kind: KIND_GROUP.to_string(),
            id: "media".to_string(),
            attributes: json!({ "is_superuser": false, "description": "", "users": [] }),
        }];
        let changes = plan(&desired, &observed);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "update");
    }

    #[test]
    fn a_foreign_group_is_never_updated() {
        let observed = vec![to_resource(&group("admins", false, json!({})), &marker())];
        assert!(plan(&[resource("admins", true)], &observed).is_empty());
    }

    #[test]
    fn an_owned_group_outside_the_declaration_is_deleted() {
        let observed = vec![to_resource(
            &group("old", false, json!({ "nod": "owned" })),
            &marker(),
        )];
        let changes = plan(&[], &observed);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "delete");
        assert!(changes[0].destructive);
    }

    #[test]
    fn a_foreign_group_outside_the_declaration_is_left_alone() {
        let observed = vec![to_resource(&group("foreign", false, json!({})), &marker())];
        assert!(plan(&[], &observed).is_empty());
    }

    #[test]
    fn stamping_preserves_existing_attributes_and_sets_the_marker() {
        let stamped = marker().stamp(&json!({ "description": "media" }));
        assert_eq!(stamped["description"], json!("media"));
        assert_eq!(stamped["nod"], json!("owned"));
    }

    #[test]
    fn stamping_null_attributes_starts_an_object() {
        assert_eq!(marker().stamp(&Value::Null), json!({ "nod": "owned" }));
    }

    fn application(slug: &str, provider: Option<&str>) -> crate::api::Application {
        crate::api::Application {
            pk: format!("pbm-{slug}"),
            slug: slug.to_string(),
            name: format!("App {slug}"),
            provider_obj: provider.map(|name| crate::api::ProviderSummary {
                pk: 7,
                name: name.to_string(),
                meta_model_name: "authentik_providers_proxy.proxyprovider".to_string(),
            }),
            open_in_new_tab: false,
            meta_launch_url: "https://app.example.test".to_string(),
            meta_description: String::new(),
            meta_publisher: String::new(),
            policy_engine_mode: "any".to_string(),
            group: String::new(),
            meta_hide: false,
        }
    }

    fn desired_application(slug: &str, name: &str) -> Resource {
        Resource {
            kind: KIND_APPLICATION.to_string(),
            id: slug.to_string(),
            attributes: json!({ "name": name }),
        }
    }

    #[test]
    fn an_application_maps_slug_to_id_and_provider_name() {
        let mapped =
            application_resource(&application("grafana", Some("grafana-oauth")), Vec::new());
        assert_eq!(mapped.id, "grafana");
        assert_eq!(mapped.attributes["provider"], json!("grafana-oauth"));
        assert!(
            !mapped.owned,
            "an application has no marker; the core's record owns it"
        );
    }

    #[test]
    fn an_application_without_a_provider_maps_to_an_empty_name() {
        let mapped = application_resource(&application("bookmark", None), Vec::new());
        assert_eq!(mapped.attributes["provider"], json!(""));
    }

    #[test]
    fn a_missing_application_is_created() {
        let changes = plan(&[desired_application("grafana", "App grafana")], &[]);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "create");
        assert_eq!(changes[0].resource.kind, KIND_APPLICATION);
        assert!(changes[0].owned);
    }

    #[test]
    fn an_owned_application_with_a_different_name_is_updated() {
        let mut observed = application_resource(&application("grafana", None), Vec::new());
        observed.owned = true;
        let changes = plan(&[desired_application("grafana", "Grafana")], &[observed]);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "update");
    }

    #[test]
    fn an_unowned_application_is_left_alone() {
        let observed = application_resource(&application("grafana", None), Vec::new());
        let changes = plan(&[desired_application("grafana", "Grafana")], &[observed]);
        assert!(
            changes.is_empty(),
            "a foreign application is never modified (ADR-037)"
        );
    }

    #[test]
    fn an_owned_undeclared_application_is_deleted() {
        let mut observed = application_resource(&application("grafana", None), Vec::new());
        observed.owned = true;
        let changes = plan(&[], &[observed]);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "delete");
        assert!(changes[0].destructive);
    }

    fn binding(target: &str, group: &str, enabled: bool, policy: bool) -> crate::api::Binding {
        crate::api::Binding {
            pk: format!("binding-{group}-{policy}"),
            target: Some(target.to_string()),
            group: Some(group.to_string()),
            user: None,
            policy: policy.then(|| "policy".to_string()),
            enabled,
        }
    }

    #[test]
    fn access_groups_are_the_enabled_group_bindings() {
        let groups = vec![
            group("infra", false, json!({})),
            group("media", false, json!({})),
        ];
        let bindings = vec![
            binding("pbm-app", "pk-infra", true, false),
            binding("pbm-app", "pk-media", false, false),
            binding("pbm-other", "pk-infra", true, false),
        ];

        assert_eq!(access_groups(&bindings, "pbm-app", &groups), vec!["infra"]);
    }

    #[test]
    fn a_policy_binding_is_not_an_access_group() {
        let groups = vec![group("infra", false, json!({}))];
        let bindings = vec![binding("pbm-app", "pk-infra", true, true)];

        assert!(access_groups(&bindings, "pbm-app", &groups).is_empty());
    }

    #[test]
    fn an_unknown_group_in_a_binding_is_ignored() {
        let bindings = vec![binding("pbm-app", "pk-missing", true, false)];

        assert!(access_groups(&bindings, "pbm-app", &[]).is_empty());
    }

    #[test]
    fn a_different_audience_is_an_update() {
        let mut observed =
            application_resource(&application("grafana", None), vec!["media".to_string()]);
        observed.owned = true;
        let want = Resource {
            kind: KIND_APPLICATION.to_string(),
            id: "grafana".to_string(),
            attributes: json!({ "name": "App grafana", "access_groups": ["infra"] }),
        };

        let changes = plan(&[want], &[observed]);

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, "update");
    }

    fn proxy_provider(name: &str, mode: &str) -> crate::api::ProxyProvider {
        crate::api::ProxyProvider {
            pk: 7,
            name: name.to_string(),
            mode: mode.to_string(),
            external_host: "https://bazarr.lan.vyrx.de".to_string(),
            cookie_domain: String::new(),
            authorization_flow: Some("flow-auth".to_string()),
            invalidation_flow: Some("flow-inval".to_string()),
        }
    }

    fn flow(pk: &str, slug: &str) -> crate::api::Flow {
        crate::api::Flow {
            pk: pk.to_string(),
            slug: slug.to_string(),
        }
    }

    fn oauth2_provider(name: &str) -> crate::api::OAuth2Provider {
        crate::api::OAuth2Provider {
            pk: 3,
            name: name.to_string(),
            client_id: "client".to_string(),
            authorization_flow: Some("flow-auth".to_string()),
            invalidation_flow: None,
            redirect_uris: vec![crate::api::RedirectUri {
                url: "https://app.example.test/callback".to_string(),
            }],
            sub_mode: "user_email".to_string(),
            include_claims_in_id_token: true,
            grant_types: vec!["authorization_code".to_string()],
            access_token_validity: "hours=1".to_string(),
            property_mappings: vec!["scope-openid".to_string()],
            signing_key: None,
        }
    }

    fn scope(pk: &str, managed: &str) -> crate::api::ScopeMapping {
        crate::api::ScopeMapping {
            pk: pk.to_string(),
            name: managed.rsplit('/').next().unwrap_or(managed).to_string(),
            managed: Some(managed.to_string()),
            scope_name: String::new(),
            expression: String::new(),
            description: String::new(),
        }
    }

    #[test]
    fn an_oauth2_provider_maps_flows_and_scopes_to_stable_names() {
        let flows = vec![flow("flow-auth", "default-provider-authorization-explicit-consent")];
        let scopes = vec![
            scope("scope-openid", "goauthentik.io/providers/oauth2/scope-openid"),
            scope("scope-email", "goauthentik.io/providers/oauth2/scope-email"),
        ];
        let observed = oauth2_provider_resource(&oauth2_provider("grafana"), &flows, &scopes, &[]);

        assert_eq!(observed.kind, KIND_PROVIDER_OAUTH2);
        assert_eq!(observed.id, "grafana");
        assert_eq!(
            observed.attributes["authorization_flow"],
            json!("default-provider-authorization-explicit-consent")
        );
        assert_eq!(observed.attributes["property_mappings"], json!(["openid"]));
        assert!(!observed.owned, "a provider has no marker; the record owns it");
    }

    #[test]
    fn an_oauth2_provider_never_carries_the_client_secret() {
        // The API returns the secret; the observed resource must not. The
        // resource is built from a struct that has no such field, so this test
        // guards the shape rather than a filter (ADR-043).
        let observed = oauth2_provider_resource(&oauth2_provider("grafana"), &[], &[], &[]);
        assert!(observed.attributes.get("client_secret").is_none());
    }

    #[test]
    fn the_secret_locator_is_declared_but_never_compared() {
        // A declaration names where the secret lives; the observation cannot
        // echo it. Comparing it would plan an update every cycle (ADR-043).
        let desired = vec![Resource {
            kind: KIND_PROVIDER_OAUTH2.to_string(),
            id: "grafana".to_string(),
            attributes: json!({
                "client_id": "client",
                "client_secret_env": "GRAFANA_CLIENT_SECRET"
            }),
        }];
        let mut observed = vec![ObservedResource {
            kind: KIND_PROVIDER_OAUTH2.to_string(),
            id: "grafana".to_string(),
            attributes: json!({ "client_id": "client" }),
            owned: true,
        }];

        assert!(plan(&desired, &observed).is_empty());

        // Everything else still drifts.
        let changed = vec![ObservedResource {
            attributes: json!({ "client_id": "other" }),
            ..observed.remove(0)
        }];
        assert_eq!(plan(&desired, &changed)[0].kind, "update");
    }

    #[test]
    fn a_keypair_reports_facts_and_never_material() {
        let pair = crate::api::CertificateKeyPair {
            pk: "key-uuid".to_string(),
            name: "nod OIDC signing key".to_string(),
            key_type: Some("rsa".to_string()),
            fingerprint_sha256: Some("ab:cd".to_string()),
        };
        let observed = certificate_keypair_resource(&pair);

        assert_eq!(observed.kind, KIND_CERTIFICATE_KEYPAIR);
        assert_eq!(observed.id, "nod OIDC signing key");
        assert_eq!(observed.attributes["key_type"], json!("rsa"));
        assert_eq!(observed.attributes["fingerprint_sha256"], json!("ab:cd"));
        assert!(!observed.owned, "a keypair has no marker; the record owns it");
    }

    #[test]
    fn an_oauth2_provider_names_its_signing_key() {
        let keys = vec![crate::api::CertificateKeyPair {
            pk: "key-uuid".to_string(),
            name: "nod OIDC signing key".to_string(),
            key_type: Some("rsa".to_string()),
            fingerprint_sha256: None,
        }];
        let mut provider = oauth2_provider("grafana");
        provider.signing_key = Some("key-uuid".to_string());

        let observed = oauth2_provider_resource(&provider, &[], &[], &keys);
        assert_eq!(observed.attributes["signing_key"], json!("nod OIDC signing key"));
    }

    #[test]
    fn an_unnameable_signing_key_is_omitted_not_invented() {
        // Authentik's managed internal certificate is invisible to the API. A
        // pk we cannot name must stay out of the resource (ADR-044), so a
        // declaration that names one plans exactly one update.
        let mut provider = oauth2_provider("grafana");
        provider.signing_key = Some("managed-uuid".to_string());

        let observed = oauth2_provider_resource(&provider, &[], &[], &[]);
        assert!(observed.attributes.get("signing_key").is_none());
    }

    #[test]
    fn a_scope_mapping_maps_its_scope_and_expression() {
        let mapping = crate::api::ScopeMapping {
            pk: "mapping-uuid".to_string(),
            name: "grafana-username".to_string(),
            managed: None,
            scope_name: "username".to_string(),
            expression: "return {\"username\": request.user.username}".to_string(),
            description: String::new(),
        };
        let observed = scope_mapping_resource(&mapping);

        assert_eq!(observed.kind, KIND_SCOPE_MAPPING);
        assert_eq!(observed.id, "grafana-username");
        assert_eq!(observed.attributes["scope_name"], json!("username"));
        assert_eq!(
            observed.attributes["expression"],
            json!("return {\"username\": request.user.username}")
        );
        assert!(!observed.owned, "a mapping has no marker; the record owns it");
    }

    #[test]
    fn a_scope_mapping_is_created_before_the_provider_that_names_it() {
        let desired = vec![
            Resource {
                kind: KIND_PROVIDER_OAUTH2.to_string(),
                id: "grafana".to_string(),
                attributes: json!({}),
            },
            Resource {
                kind: KIND_SCOPE_MAPPING.to_string(),
                id: "grafana-username".to_string(),
                attributes: json!({ "scope_name": "username" }),
            },
        ];

        let changes = plan(&desired, &[]);
        assert_eq!(changes[0].resource.kind, KIND_SCOPE_MAPPING);
        assert_eq!(changes[1].resource.kind, KIND_PROVIDER_OAUTH2);
    }

    #[test]
    fn a_proxy_provider_maps_flow_uuids_to_slugs() {
        let flows = vec![flow("flow-auth", "auth"), flow("flow-inval", "inval")];
        let mapped = proxy_provider_resource(
            &proxy_provider("Provider for Bazarr", "forward_single"),
            &flows,
        );

        assert_eq!(mapped.kind, KIND_PROVIDER_PROXY);
        assert_eq!(mapped.id, "Provider for Bazarr");
        assert_eq!(mapped.attributes["authorization_flow"], json!("auth"));
        assert_eq!(mapped.attributes["invalidation_flow"], json!("inval"));
        assert!(
            !mapped.owned,
            "a provider has no marker; the record owns it"
        );
    }

    #[test]
    fn a_missing_flow_maps_to_an_empty_slug() {
        let mapped = proxy_provider_resource(&proxy_provider("p", "forward_single"), &[]);
        assert_eq!(mapped.attributes["authorization_flow"], json!(""));
    }

    #[test]
    fn a_provider_is_created_before_the_application_that_names_it() {
        let desired = vec![
            Resource {
                kind: KIND_APPLICATION.to_string(),
                id: "app".to_string(),
                attributes: json!({ "provider": "p" }),
            },
            Resource {
                kind: KIND_PROVIDER_PROXY.to_string(),
                id: "p".to_string(),
                attributes: json!({}),
            },
        ];

        let changes = plan(&desired, &[]);

        assert_eq!(changes[0].resource.kind, KIND_PROVIDER_PROXY);
        assert_eq!(changes[1].resource.kind, KIND_APPLICATION);
    }

    #[test]
    fn an_application_is_deleted_before_its_provider() {
        let observed = vec![
            ObservedResource {
                kind: KIND_PROVIDER_PROXY.to_string(),
                id: "p".to_string(),
                attributes: json!({}),
                owned: true,
            },
            ObservedResource {
                kind: KIND_APPLICATION.to_string(),
                id: "app".to_string(),
                attributes: json!({}),
                owned: true,
            },
        ];

        let changes = plan(&[], &observed);

        assert_eq!(changes[0].resource.kind, KIND_APPLICATION);
        assert_eq!(changes[1].resource.kind, KIND_PROVIDER_PROXY);
    }

    fn provider_summary(name: &str, pk: i64) -> crate::api::ProviderSummary {
        crate::api::ProviderSummary {
            pk,
            name: name.to_string(),
            meta_model_name: "authentik_providers_proxy.proxyprovider".to_string(),
        }
    }

    fn outpost(name: &str, managed: Option<&str>) -> crate::api::Outpost {
        crate::api::Outpost {
            pk: "outpost-uuid".to_string(),
            name: name.to_string(),
            kind: "proxy".to_string(),
            managed: managed.map(str::to_string),
            providers: vec![7],
            config: json!({
                "authentik_host": "https://auth.vyrx.de",
                "authentik_host_browser": "https://auth.vyrx.de",
                "authentik_host_insecure": false,
            }),
        }
    }

    #[test]
    fn an_outpost_maps_provider_pks_to_names_and_keeps_the_host_keys() {
        let providers = vec![provider_summary("Provider for Bazarr", 7)];
        let mapped = outpost_resource(
            &outpost(
                "authentik Embedded Outpost",
                Some("goauthentik.io/outposts/embedded"),
            ),
            &providers,
        );

        assert_eq!(mapped.kind, KIND_OUTPOST);
        assert_eq!(mapped.id, "authentik Embedded Outpost");
        assert_eq!(mapped.attributes["type"], json!("proxy"));
        assert_eq!(
            mapped.attributes["providers"],
            json!(["Provider for Bazarr"])
        );
        assert_eq!(
            mapped.attributes["config"]["authentik_host"],
            json!("https://auth.vyrx.de")
        );
        assert!(
            !mapped.owned,
            "an outpost has no marker; the record owns it"
        );
    }

    #[test]
    fn an_outpost_orders_providers_before_it_and_applications_after() {
        let desired = vec![
            Resource {
                kind: KIND_APPLICATION.to_string(),
                id: "app".to_string(),
                attributes: json!({}),
            },
            Resource {
                kind: KIND_OUTPOST.to_string(),
                id: "outpost".to_string(),
                attributes: json!({}),
            },
            Resource {
                kind: KIND_PROVIDER_PROXY.to_string(),
                id: "provider".to_string(),
                attributes: json!({}),
            },
        ];

        let changes = plan(&desired, &[]);

        assert_eq!(changes[0].resource.kind, KIND_PROVIDER_PROXY);
        assert_eq!(changes[1].resource.kind, KIND_OUTPOST);
        assert_eq!(changes[2].resource.kind, KIND_APPLICATION);
    }

    #[test]
    fn an_application_is_deleted_before_its_outpost_and_provider() {
        let observed = vec![
            ObservedResource {
                kind: KIND_PROVIDER_PROXY.to_string(),
                id: "p".to_string(),
                attributes: json!({}),
                owned: true,
            },
            ObservedResource {
                kind: KIND_OUTPOST.to_string(),
                id: "o".to_string(),
                attributes: json!({}),
                owned: true,
            },
            ObservedResource {
                kind: KIND_APPLICATION.to_string(),
                id: "a".to_string(),
                attributes: json!({}),
                owned: true,
            },
        ];

        let changes = plan(&[], &observed);

        assert_eq!(changes[0].resource.kind, KIND_APPLICATION);
        assert_eq!(changes[1].resource.kind, KIND_OUTPOST);
        assert_eq!(changes[2].resource.kind, KIND_PROVIDER_PROXY);
    }

    #[test]
    fn other_kinds_are_ignored() {
        let desired = vec![Resource {
            kind: "authentik.flow".to_string(),
            id: "flow".to_string(),
            attributes: json!({}),
        }];
        assert!(plan(&desired, &[]).is_empty());
    }
}
