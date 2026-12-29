//! `nod-provider-cloudflare`: the Cloudflare DNS provider for nod (ADR-030).
//!
//! Speaks JSON Lines over stdin/stdout. This package depends on no nod crate:
//! the protocol is the contract, and a provider that imports the core would be
//! a plugin, not an ecosystem.

mod cf;
mod model;

use std::io::{self, BufRead, Write};

use serde_json::{json, Value};

use cf::{CfError, Cloudflare};
use model::{Desired, Resource};

/// Protocol major version this provider speaks.
const PROTOCOL: u32 = 2;

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }

        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("invalid request: {error}");
                std::process::exit(1);
            }
        };

        let response = match request.get("op").and_then(Value::as_str) {
            None => handshake(),
            Some("observe") => observe(&request),
            Some("plan") => plan(&request),
            Some("apply") => apply(&request),
            Some("adopt") => adopt(&request),
            Some(other) => {
                eprintln!("unknown operation: {other}");
                std::process::exit(1);
            }
        };

        match serde_json::to_string(&response) {
            Ok(text) => {
                if writeln!(stdout, "{text}").is_err() {
                    break;
                }
                let _ = stdout.flush();
            }
            Err(error) => {
                eprintln!("cannot serialise response: {error}");
                std::process::exit(1);
            }
        }
    }
}

/// Resource kinds and their attribute schemas (protocol v2).
fn kinds() -> Value {
    json!([
        {
            "id": "dns.record",
            "description": "A DNS record in the zone",
            "attributes_schema": {
                "type": "object",
                "properties": {
                    "type": { "type": "string", "minLength": 1, "description": "Record type, e.g. A, CNAME or TXT" },
                    "name": { "type": "string", "minLength": 1, "description": "Record name" },
                    "content": { "type": "string", "description": "Record content" },
                    "ttl": { "type": "integer", "minimum": 1, "description": "TTL in seconds; 1 means automatic" },
                    "proxied": { "type": "boolean", "description": "Whether Cloudflare proxies the record" },
                    "record_id": { "type": "string", "description": "Cloudflare record id (bookkeeping)" },
                    "comment": { "type": ["string", "null"], "description": "Record comment carrying the ownership marker" }
                }
            }
        },
        {
            "id": "zone.settings",
            "description": "Zone edge settings singleton",
            "attributes_schema": {
                "type": "object",
                "properties": {
                    "ssl": { "type": "string", "enum": ["off", "flexible", "full", "strict"] },
                    "always_use_https": { "type": "string", "enum": ["on", "off"] },
                    "min_tls_version": { "type": "string", "enum": ["1.0", "1.1", "1.2", "1.3"] }
                }
            }
        }
    ])
}

/// The handshake answer.
fn handshake() -> Value {
    json!({
        "provider": "cloudflare",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL,
        "kinds": kinds(),
        "operations": ["adopt"],
        "ownership": "marker",
        "settings_schema": {
            "type": "object",
            "required": ["zone"],
            "properties": {
                "zone": { "type": "string", "description": "Zone name, e.g. example.com" },
                "token_env": {
                    "type": "string",
                    "default": "CLOUDFLARE_API_TOKEN",
                    "description": "Environment variable holding the API token"
                }
            }
        }
    })
}

/// Provider settings for one request.
struct Settings {
    zone: String,
    token: String,
}

/// Reads settings from the request, or explains what is missing.
fn settings(request: &Value) -> Result<Settings, String> {
    let config = request.get("config").cloned().unwrap_or_else(|| json!({}));
    let zone = config
        .get("zone")
        .and_then(Value::as_str)
        .ok_or_else(|| "config.zone is required".to_string())?;
    let token_env = config
        .get("token_env")
        .and_then(Value::as_str)
        .unwrap_or("CLOUDFLARE_API_TOKEN");
    let token = std::env::var(token_env)
        .map_err(|_| format!("environment variable {token_env} is not set"))?;

    Ok(Settings {
        zone: zone.to_string(),
        token,
    })
}

/// An error answer.
///
/// Never an empty result: `resources: []` would read as an empty zone and turn
/// an unobserved world into a healthy one.
fn error_message(kind: &str, message: &str) -> Value {
    json!({ "error": { "kind": kind, "message": message } })
}

/// Maps an API error to an error answer.
fn api_error(error: &CfError) -> Value {
    error_message(error.condition_kind(), error.detail())
}

/// Observes every DNS record and the zone's edge settings.
fn observe(request: &Value) -> Value {
    let settings = match settings(request) {
        Ok(settings) => settings,
        Err(message) => return error_message("config", &message),
    };
    let client = Cloudflare::new(settings.token);

    let zone_id = match client.zone_id(&settings.zone) {
        Ok(zone_id) => zone_id,
        Err(error) => return api_error(&error),
    };
    let records = match client.list_records(&zone_id) {
        Ok(records) => records,
        Err(error) => return api_error(&error),
    };
    let zone_settings = match client.zone_settings(&zone_id) {
        Ok(settings) => settings,
        Err(error) => return api_error(&error),
    };

    let mut resources: Vec<Value> = records
        .iter()
        .map(|record| {
            let (resource, owned) = model::to_resource(record);
            json!({
                "kind": resource.kind,
                "id": resource.id,
                "attributes": resource.attributes,
                "owned": owned,
            })
        })
        .collect();

    let singleton = model::settings_resource(&zone_settings);
    resources.push(json!({
        "kind": singleton.kind,
        "id": singleton.id,
        "attributes": singleton.attributes,
        // A singleton is owned by the declaration: another tool cannot
        // "create" a zone's settings, and absence means "do not change".
        "owned": true,
    }));

    json!({ "resources": resources, "conditions": [] })
}

/// Parses the observed resources the core passed back.
fn observed_resources(request: &Value) -> Vec<(Resource, bool)> {
    request
        .get("observed")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let resource: Resource = serde_json::from_value(json!({
                        "kind": item.get("kind")?,
                        "id": item.get("id")?,
                        "attributes": item.get("attributes").cloned().unwrap_or_else(|| json!({})),
                    }))
                    .ok()?;
                    let owned = item.get("owned").and_then(Value::as_bool).unwrap_or(false);
                    Some((resource, owned))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Plans by comparing the declaration with the observation.
fn plan(request: &Value) -> Value {
    let desired: Vec<Desired> = request
        .get("desired")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or_else(|error| {
            eprintln!("invalid desired state: {error}");
            None
        })
        .unwrap_or_default();

    let changes = model::plan(&desired, &observed_resources(request));
    json!({ "changes": changes, "conditions": [] })
}

/// Applies the changes the core approved.
fn apply(request: &Value) -> Value {
    let settings = match settings(request) {
        Ok(settings) => settings,
        Err(message) => return error_message("config", &message),
    };
    let client = Cloudflare::new(settings.token);
    let zone_id = match client.zone_id(&settings.zone) {
        Ok(zone_id) => zone_id,
        Err(error) => return api_error(&error),
    };

    let empty = Vec::new();
    let changes = request
        .get("changes")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut applied = Vec::new();
    for change in changes {
        let kind = change.get("kind").and_then(Value::as_str).unwrap_or("");
        let resource = change.get("resource").cloned().unwrap_or_else(|| json!({}));
        let resource_kind = resource
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = resource
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attributes = resource
            .get("attributes")
            .cloned()
            .unwrap_or_else(|| json!({}));

        if kind == "update" || kind == "delete" {
            if let Err(message) =
                check_expected(&client, &zone_id, change, &resource_kind, &id)
            {
                applied.push(conflict(&resource_kind, &id, &message));
                continue;
            }
        }

        let result = match kind {
            "create" => create_record(&client, &zone_id, &attributes),
            "update" => {
                if resource_kind == model::SETTINGS_KIND {
                    update_zone_settings(&client, &zone_id, &attributes)
                } else {
                    update_record(&client, &zone_id, &attributes)
                }
            }
            "delete" => delete_record(&client, &zone_id, &attributes),
            other => Err(CfError::Transient(format!("unknown change kind: {other}"))),
        };

        applied.push(match result {
            Ok(()) => json!({ "kind": resource_kind, "id": id, "ok": true }),
            Err(error) => {
                let error_kind = error.condition_kind();
                json!({
                    "kind": resource_kind,
                    "id": id,
                    "ok": false,
                    "message": error.detail(),
                    "error": { "kind": error_kind, "message": error.detail() }
                })
            }
        });
    }

    json!({ "applied": applied, "conditions": [] })
}

fn conflict(resource_kind: &str, id: &str, message: &str) -> Value {
    json!({
        "kind": resource_kind,
        "id": id,
        "ok": false,
        "message": message,
        "error": { "kind": "conflict", "message": message }
    })
}

/// Verifies the resource still matches the state the core observed.
///
/// Cloudflare refetches the record list or zone settings immediately before
/// each mutating change. The check and the subsequent PATCH/DELETE are two API
/// calls rather than one atomic transaction, so a concurrent change in the
/// window between them is not detectable by the provider.
fn check_expected(
    client: &Cloudflare,
    zone_id: &str,
    change: &Value,
    resource_kind: &str,
    id: &str,
) -> Result<(), String> {
    let expected = change
        .get("expected")
        .filter(|value| value.is_object())
        .ok_or_else(|| "missing expected state for mutation".to_string())?;
    let expected_kind = expected.get("kind").and_then(Value::as_str).unwrap_or("");
    let expected_id = expected.get("id").and_then(Value::as_str).unwrap_or("");
    if expected_kind != resource_kind || expected_id != id {
        return Err("expected state names another resource".to_string());
    }
    let expected_attributes = expected
        .get("attributes")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match resource_kind {
        model::RECORD_KIND => {
            let records = client
                .list_records(zone_id)
                .map_err(|error| format!("cannot verify current state: {}", error.detail()))?;
            let current = records.iter().find(|record| {
                let (resource, _) = model::to_resource(record);
                resource.id == id
            });
            let Some(record) = current else {
                return Err("resource vanished since observation".to_string());
            };
            let (resource, _) = model::to_resource(record);
            if resource.attributes != expected_attributes {
                return Err("resource changed since observation".to_string());
            }
        }
        model::SETTINGS_KIND => {
            let settings = client
                .zone_settings(zone_id)
                .map_err(|error| format!("cannot verify current state: {}", error.detail()))?;
            let resource = model::settings_resource(&settings);
            if resource.attributes != expected_attributes {
                return Err("resource changed since observation".to_string());
            }
        }
        _ => {}
    }
    Ok(())
}

/// Attributes as strings/numbers, with the defaults Cloudflare expects.
fn field_str(attributes: &Value, key: &str) -> String {
    attributes
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn field_u32(attributes: &Value, key: &str, default: u32) -> u32 {
    attributes
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as u32)
        .unwrap_or(default)
}

fn field_bool(attributes: &Value, key: &str) -> bool {
    attributes
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The comment that marks a record as ours.
const MARKER_COMMENT: &str = "nod:managed";

fn create_record(client: &Cloudflare, zone_id: &str, attributes: &Value) -> Result<(), CfError> {
    client
        .create_record(
            zone_id,
            &field_str(attributes, "type"),
            &field_str(attributes, "name"),
            &field_str(attributes, "content"),
            field_u32(attributes, "ttl", 1),
            field_bool(attributes, "proxied"),
            MARKER_COMMENT,
        )
        .map(|_| ())
}

fn update_record(client: &Cloudflare, zone_id: &str, attributes: &Value) -> Result<(), CfError> {
    client.update_record(
        zone_id,
        &field_str(attributes, "record_id"),
        &field_str(attributes, "type"),
        &field_str(attributes, "name"),
        &field_str(attributes, "content"),
        field_u32(attributes, "ttl", 1),
        field_bool(attributes, "proxied"),
        MARKER_COMMENT,
    )
}

fn delete_record(client: &Cloudflare, zone_id: &str, attributes: &Value) -> Result<(), CfError> {
    client.delete_record(zone_id, &field_str(attributes, "record_id"))
}

/// Sets the three edge settings, validating their shape first.
fn update_zone_settings(
    client: &Cloudflare,
    zone_id: &str,
    attributes: &Value,
) -> Result<(), CfError> {
    let ssl = field_str(attributes, "ssl");
    if !matches!(ssl.as_str(), "off" | "flexible" | "full" | "strict") {
        return Err(CfError::Config(format!("invalid ssl mode `{ssl}`")));
    }

    let always_use_https = field_str(attributes, "always_use_https");
    if !matches!(always_use_https.as_str(), "on" | "off") {
        return Err(CfError::Config(format!(
            "invalid always_use_https value `{always_use_https}`"
        )));
    }

    let min_tls_version = field_str(attributes, "min_tls_version");
    if !matches!(min_tls_version.as_str(), "1.0" | "1.1" | "1.2" | "1.3") {
        return Err(CfError::Config(format!(
            "invalid min_tls_version `{min_tls_version}`"
        )));
    }

    client.patch_setting(zone_id, "ssl", &ssl)?;
    client.patch_setting(zone_id, "always_use_https", &always_use_https)?;
    client.patch_setting(zone_id, "min_tls_version", &min_tls_version)?;
    Ok(())
}

/// Stamps the ownership marker on existing records, changing nothing else.
fn adopt(request: &Value) -> Value {
    let settings = match settings(request) {
        Ok(settings) => settings,
        Err(message) => return error_message("config", &message),
    };
    let client = Cloudflare::new(settings.token);
    let zone_id = match client.zone_id(&settings.zone) {
        Ok(zone_id) => zone_id,
        Err(error) => return api_error(&error),
    };

    let empty = Vec::new();
    let resources = request
        .get("resources")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut adopted = Vec::new();
    for resource in resources {
        let id = resource
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attributes = resource
            .get("attributes")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let resource_kind = resource
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or(model::RECORD_KIND);
        adopted.push(match stamp_record(&client, &zone_id, &attributes) {
            Ok(()) => json!({ "kind": resource_kind, "id": id, "ok": true }),
            Err(error) => json!({
                "kind": resource_kind,
                "id": id,
                "ok": false,
                "message": error.detail(),
                "error": { "kind": error.condition_kind(), "message": error.detail() }
            }),
        });
    }

    json!({ "adopted": adopted, "conditions": [] })
}

/// Sets the marker without touching type, name, content, TTL or proxy state.
fn stamp_record(client: &Cloudflare, zone_id: &str, attributes: &Value) -> Result<(), CfError> {
    let record_id = field_str(attributes, "record_id");
    if record_id.is_empty() {
        return Err(CfError::Config(
            "record_id is required to adopt a record".to_string(),
        ));
    }
    client.patch_comment(zone_id, &record_id, MARKER_COMMENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_matches_the_handshake() {
        let manifest: Value =
            serde_json::from_str(include_str!("../provider.json")).expect("manifest parses");
        let handshake = handshake();
        assert_eq!(manifest["name"], handshake["provider"]);
        assert_eq!(manifest["protocol"], handshake["protocol"]);
        assert_eq!(manifest["kinds"], handshake["kinds"]);
        assert_eq!(manifest["operations"], handshake["operations"]);
        assert_eq!(manifest["ownership"], handshake["ownership"]);
    }
}
