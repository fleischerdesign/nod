//! Provider settings validation against the handshake's `settings_schema`.
//!
//! The core owns the protocol and therefore validates provider settings before
//! handing them to an executable: a malformed setting should fail with a clear
//! path before any observe, plan or apply call. Validation is deliberately in
//! the application layer; the domain keeps only the opaque settings value.

use serde_json::Value;

use nod_domain::errors::NodError;

/// Validates `settings` against a provider's JSON Schema (draft 2020-12).
///
/// A missing (`null`) or empty (`{}`) schema allows any settings, preserving
/// compatibility with providers that do not describe their settings.
/// Otherwise the schema must be an object describing an object, and every
/// validation failure is reported as [`NodError::Provider`] with the instance
/// path and message.
pub fn validate_settings(schema: &Value, settings: &Value) -> Result<(), NodError> {
    if schema.is_null() || schema.as_object().is_some_and(|object| object.is_empty()) {
        return Ok(());
    }
    let Some(object) = schema.as_object() else {
        return Err(NodError::provider("settings_schema must be a JSON object"));
    };
    if let Some(kind) = object.get("type") {
        if kind.as_str() != Some("object") {
            return Err(NodError::provider(
                "settings_schema must describe an object (`type: object`)",
            ));
        }
    }
    if let Some(required) = object.get("required") {
        let Some(required) = required.as_array() else {
            return Err(NodError::provider(
                "settings_schema.required must be an array",
            ));
        };
        if required.iter().any(|key| !key.is_string()) {
            return Err(NodError::provider(
                "settings_schema.required must contain strings",
            ));
        }
    }

    let errors = schema_validation_errors(schema, settings, "settings", "settings_schema")?;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(NodError::provider(format!(
            "invalid provider settings: {}",
            errors.join("; ")
        )))
    }
}

/// Validates `value` against a JSON Schema, returning path-prefixed errors.
///
/// A missing (`null`) or empty (`{}`) schema allows any value. The prefix is
/// prepended to each instance path, for example `settings/state` or
/// `desired.resources[0] (dns.record/A:www).attributes/ttl`. Compilation errors
/// name `schema_label`.
pub fn schema_validation_errors(
    schema: &Value,
    value: &Value,
    prefix: &str,
    schema_label: &str,
) -> Result<Vec<String>, NodError> {
    if schema.is_null() || schema.as_object().is_some_and(|object| object.is_empty()) {
        return Ok(Vec::new());
    }
    if !schema.is_object() {
        return Err(NodError::provider(format!(
            "{schema_label} must be a JSON object"
        )));
    }
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| NodError::provider(format!("invalid {schema_label}: {error}")))?;
    Ok(validator
        .iter_errors(value)
        .map(|error| {
            let path = error.instance_path().to_string();
            if path.is_empty() {
                format!("{prefix}: {error}")
            } else {
                format!("{prefix}{path}: {error}")
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_or_empty_schema_allows_any_settings() {
        assert!(validate_settings(&Value::Null, &json!({ "anything": true })).is_ok());
        assert!(validate_settings(&json!({}), &json!([1, 2, 3])).is_ok());
    }

    #[test]
    fn a_required_key_must_be_present() {
        let schema = json!({ "type": "object", "required": ["state"] });
        let error = validate_settings(&schema, &json!({})).unwrap_err();
        assert!(matches!(error, NodError::Provider { .. }));
        assert!(error.to_string().contains("state"), "{error}");

        assert!(validate_settings(&schema, &json!({ "state": "/tmp/state.json" })).is_ok());
    }

    #[test]
    fn a_type_mismatch_reports_the_instance_path() {
        let schema = json!({
            "type": "object",
            "properties": {
                "state": { "type": "string" },
                "retries": { "type": "integer", "minimum": 1 }
            }
        });
        let error = validate_settings(&schema, &json!({ "state": 7 })).unwrap_err();
        assert!(matches!(error, NodError::Provider { .. }));
        let message = error.to_string();
        assert!(message.contains("settings/state"), "{message}");
        assert!(message.contains("string"), "{message}");

        let error =
            validate_settings(&schema, &json!({ "state": "ok", "retries": 0 })).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("settings/retries"), "{message}");
        assert!(message.contains("minimum"), "{message}");
    }

    #[test]
    fn schema_shape_is_checked_before_compilation() {
        assert!(validate_settings(&json!([]), &json!({})).is_err());
        assert!(validate_settings(&json!({ "type": "string" }), &json!({})).is_err());
        assert!(validate_settings(
            &json!({ "type": "object", "required": "state" }),
            &json!({})
        )
        .is_err());
        assert!(
            validate_settings(&json!({ "type": "object", "required": [1] }), &json!({})).is_err()
        );
    }

    #[test]
    fn settings_must_satisfy_an_object_schema() {
        let schema = json!({ "type": "object", "required": ["state"] });
        let error = validate_settings(&schema, &json!([])).unwrap_err();
        assert!(matches!(error, NodError::Provider { .. }));
        assert!(error.to_string().contains("settings"), "{error}");
    }
}
