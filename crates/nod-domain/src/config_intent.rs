//! Pure intent model, admissibility checks, closure attribution and write-gate
//! derivation for the CFG-3 greenfield intent compiler (spec §18).
//!
//! This module contains no I/O, no subprocess calls and no Nix syntax,
//! framework or option names. Surface adapters supply observation data;
//! Git infrastructure supplies file receipts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical::canonical_json;
use crate::config_layer::{CheckReport, ProofFailure, ProofReason, ProofResult, SystemCheckReport};
use crate::errors::NodError;

/// Surface id for the only CFG-3 surface (NixOS flakes).
pub const INTENT_SURFACE_NIXOS: &str = "nixos";
/// Schema version of intent documents supported by CFG-3.
pub const INTENT_SCHEMA_VERSION: u32 = 1;
/// CFG-4b intent schema version (superset of v1).
pub const INTENT_SCHEMA_V2: u32 = 2;
/// Loader version marker of the vendored CFG-3 loader.
pub const LOADER_VERSION_V1: &str = "1";
/// Loader version marker of the vendored CFG-4b loader.
pub const LOADER_VERSION_V2: &str = "2";
/// Maximum reason length in bytes.
pub const MAX_REASON_BYTES: usize = 500;
/// Maximum add `order` value.
pub const MAX_ORDER: u32 = 10_000;

fn intent_error(detail: impl Into<String>) -> NodError {
    NodError::config_layer("config.intent_invalid", detail)
}

/// Validated intent id (`^[a-z0-9][a-z0-9-]{0,62}$`), equal to the file stem.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IntentId(String);

impl IntentId {
    /// Validates and builds an intent id.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        let valid = !value.is_empty()
            && value.len() <= 63
            && value.bytes().enumerate().all(|(index, byte)| {
                if index == 0 {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit()
                } else {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                }
            });
        if !valid {
            return Err(intent_error(format!(
                "intent id `{value}` must match ^[a-z0-9][a-z0-9-]{{0,62}}$"
            )));
        }
        Ok(Self(value.to_string()))
    }

    /// Id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Intent file name (`<id>.json`).
    pub fn file_name(&self) -> String {
        format!("{}.json", self.0)
    }
}

impl fmt::Display for IntentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for IntentId {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for IntentId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for IntentId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        IntentId::parse(&value).map_err(de::Error::custom)
    }
}

impl JsonSchema for IntentId {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "IntentId".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::IntentId").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[a-z0-9][a-z0-9-]{0,62}$",
            "description": "Intent identifier; equals the intent file stem."
        })
    }
}

/// Fixed CFG-3 operation set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IntentOp {
    /// Ordinary definition at priority 100.
    Set,
    /// List/attrs merge definition at priority 100 (lists wrapped in mkOrder).
    Add,
    /// Explicit mkForce definition at priority 50.
    Override,
    /// Module exclusion (`disabledModules`), loader v2 / schema v2.
    #[serde(rename = "exclude-module")]
    ExcludeModule,
}

impl IntentOp {
    /// Stable operation token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Add => "add",
            Self::Override => "override",
            Self::ExcludeModule => "exclude-module",
        }
    }

    /// Parses an operation token.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        match value {
            "set" => Ok(Self::Set),
            "add" => Ok(Self::Add),
            "override" => Ok(Self::Override),
            "exclude-module" => Ok(Self::ExcludeModule),
            other => Err(intent_error(format!(
                "unknown intent operation `{other}` (expected set, add, override or exclude-module)"
            ))),
        }
    }
}

impl fmt::Display for IntentOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Package attribute path validation (CFG-4b C19).
pub fn validate_package_attr(attr: &[String]) -> Result<(), NodError> {
    if attr.is_empty() || attr.len() > 16 {
        return Err(intent_error(
            "package attribute must contain 1..16 segments",
        ));
    }
    for segment in attr {
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return Err(intent_error("package attribute segments must not be empty"));
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(intent_error(format!(
                "package attribute segment `{segment}` must start with an ASCII letter or `_`"
            )));
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '+' | '-')) {
            return Err(intent_error(format!(
                "package attribute segment `{segment}` contains an invalid character"
            )));
        }
        if segment.starts_with("__") {
            return Err(intent_error(format!(
                "package attribute segment `{segment}` must not start with `__`"
            )));
        }
    }
    Ok(())
}

/// Validated `value.kind:"package"` payload: one attr path or a list of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageData {
    list: bool,
    attrs: Vec<Vec<String>>,
    data: Value,
}

impl PackageData {
    /// Validates and builds a single-package payload (`set`/`override`).
    pub fn single(attr: Vec<String>) -> Result<Self, NodError> {
        validate_package_attr(&attr)?;
        let data = serde_json::json!({ "attr": attr });
        Ok(Self {
            list: false,
            attrs: vec![attr],
            data,
        })
    }

    /// Validates and builds a package-list payload (`add`).
    pub fn list(attrs: Vec<Vec<String>>) -> Result<Self, NodError> {
        for attr in &attrs {
            validate_package_attr(attr)?;
        }
        let data = Value::Array(
            attrs
                .iter()
                .map(|attr| serde_json::json!({ "attr": attr }))
                .collect(),
        );
        Ok(Self {
            list: true,
            attrs,
            data,
        })
    }

    /// Parses a `value.data` package payload from JSON, accepting the single
    /// object or list shape; operation shape is enforced by document
    /// validation.
    pub fn from_json(data: &Value) -> Result<Self, NodError> {
        match data {
            Value::Object(object) => {
                if object.len() != 1 || !object.contains_key("attr") {
                    return Err(intent_error(
                        "package data must be {\"attr\": [...]} or a list of them",
                    ));
                }
                let attr = parse_attr_value(object.get("attr"))?;
                Self::single(attr)
            }
            Value::Array(items) => {
                let mut attrs = Vec::with_capacity(items.len());
                for item in items {
                    let object = item.as_object().ok_or_else(|| {
                        intent_error("package list entries must be {\"attr\": [...]}")
                    })?;
                    if object.len() != 1 || !object.contains_key("attr") {
                        return Err(intent_error(
                            "package list entries must be {\"attr\": [...]}",
                        ));
                    }
                    attrs.push(parse_attr_value(object.get("attr"))?);
                }
                Self::list(attrs)
            }
            _ => Err(intent_error(
                "package data must be {\"attr\": [...]} or a list of them",
            )),
        }
    }

    /// Whether this payload is a list of packages (`add`).
    pub fn is_list(&self) -> bool {
        self.list
    }

    /// Attribute paths in payload order.
    pub fn attrs(&self) -> &[Vec<String>] {
        &self.attrs
    }

    /// Original JSON data (`{attr:[...]}` or `[{attr:[...]}, ...]`).
    pub fn data(&self) -> &Value {
        &self.data
    }
}

fn parse_attr_value(value: Option<&Value>) -> Result<Vec<String>, NodError> {
    let items = value
        .and_then(Value::as_array)
        .ok_or_else(|| intent_error("package attr must be an array of strings"))?;
    let mut attr = Vec::with_capacity(items.len());
    for item in items {
        attr.push(
            item.as_str()
                .ok_or_else(|| intent_error("package attr segments must be strings"))?
                .to_string(),
        );
    }
    Ok(attr)
}

/// Typed value kind (CFG-3 literal; CFG-4b package).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentValue {
    /// Typed JSON scalar/list/object data.
    Literal(Value),
    /// Package attribute path(s) resolved against the system's own `pkgs`.
    Package(PackageData),
}

impl Serialize for IntentValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serde_json::Map::new();
        match self {
            Self::Literal(data) => {
                map.insert("kind".to_string(), Value::String("literal".to_string()));
                map.insert("data".to_string(), data.clone());
            }
            Self::Package(package) => {
                map.insert("kind".to_string(), Value::String("package".to_string()));
                map.insert("data".to_string(), package.data.clone());
            }
        }
        Value::Object(map).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for IntentValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        IntentValue::from_json_value(&value).map_err(de::Error::custom)
    }
}

impl JsonSchema for IntentValue {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "IntentValue".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::IntentValue").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "required": ["kind", "data"],
            "properties": {
                "kind": { "enum": ["literal", "package"] },
                "data": {}
            },
            "additionalProperties": false
        })
    }
}

impl IntentValue {
    /// Builds a literal value.
    pub fn literal(data: Value) -> Self {
        Self::Literal(data)
    }

    /// The JSON data (literal value or package payload).
    pub fn data(&self) -> &Value {
        match self {
            Self::Literal(data) => data,
            Self::Package(package) => package.data(),
        }
    }

    /// Package payload, when this is a package value.
    pub fn package_data(&self) -> Option<&PackageData> {
        match self {
            Self::Package(package) => Some(package),
            Self::Literal(_) => None,
        }
    }

    /// Parses a value object, refusing unsupported kinds with
    /// `config.value_kind_unsupported`.
    pub fn from_json_value(value: &Value) -> Result<Self, NodError> {
        let Some(object) = value.as_object() else {
            return Err(intent_error(
                "value must be an object { \"kind\": \"literal\"|\"package\", \"data\": ... }",
            ));
        };
        if object.len() != 2 || !object.contains_key("kind") || !object.contains_key("data") {
            return Err(intent_error("value must contain exactly kind and data"));
        }
        let kind = object.get("kind").and_then(Value::as_str).unwrap_or("");
        let data = object
            .get("data")
            .cloned()
            .ok_or_else(|| intent_error("value.data is required"))?;
        match kind {
            "literal" => Ok(Self::Literal(data)),
            "package" => Ok(Self::Package(PackageData::from_json(&data)?)),
            other => Err(intent_error(format!("unknown value kind `{other}`"))),
        }
    }

    /// Parses a proposed value object, refusing unsupported kinds with
    /// `config.value_kind_unsupported`.
    pub fn from_proposal_value(value: &Value) -> Result<Self, NodError> {
        let Some(object) = value.as_object() else {
            return Err(NodError::config_layer(
                "config.value_kind_unsupported",
                "value must be an object { \"kind\": \"literal\"|\"package\", \"data\": ... }",
            ));
        };
        if object.len() != 2 || !object.contains_key("kind") || !object.contains_key("data") {
            return Err(NodError::config_layer(
                "config.value_kind_unsupported",
                "value must contain exactly kind and data",
            ));
        }
        let kind = object.get("kind").and_then(Value::as_str).unwrap_or("");
        let data = object
            .get("data")
            .cloned()
            .ok_or_else(|| intent_error("value.data is required"))?;
        match kind {
            "literal" => Ok(Self::Literal(data)),
            "package" => {
                if !data.is_object() && !data.is_array() {
                    return Err(NodError::config_layer(
                        "config.value_kind_unsupported",
                        "package data must be { \"attr\": [...] } or a list of them",
                    ));
                }
                Ok(Self::Package(PackageData::from_json(&data)?))
            }
            other => Err(NodError::config_layer(
                "config.value_kind_unsupported",
                format!(
                    "value kind `{other}` is not supported (literal and package are supported)"
                ),
            )),
        }
    }
}

/// Module reference kinds supported by `exclude-module` (CFG-4b C9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModuleKind {
    /// Repository-relative path (becomes a path value under the repo root).
    RepoPath,
    /// Module name relative to `modulesPath` (string key).
    ModulesPath,
}

impl ModuleKind {
    /// Stable token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepoPath => "repo_path",
            Self::ModulesPath => "modules_path",
        }
    }

    /// Parses a token.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        match value {
            "repo_path" => Ok(Self::RepoPath),
            "modules_path" => Ok(Self::ModulesPath),
            other => Err(intent_error(format!(
                "module.kind must be repo_path or modules_path (got `{other}`)"
            ))),
        }
    }
}

/// Module reference stored by an `exclude-module` intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModuleRef {
    /// Reference kind.
    pub kind: ModuleKind,
    /// Safe relative module path.
    pub path: String,
}

/// Validates the module path grammar (C9): segments `[A-Za-z0-9._+-]+`,
/// joined by `/`, no `.`/`..`, no leading `/`, at most 255 bytes.
pub fn validate_module_path(path: &str) -> Result<(), NodError> {
    if path.is_empty() || path.len() > 255 {
        return Err(intent_error(
            "module.path must be 1..255 bytes and not empty",
        ));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(intent_error(
            "module.path must be relative and must not end with `/`",
        ));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(intent_error(
                "module.path segments must not be empty, `.` or `..`",
            ));
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
        {
            return Err(intent_error(
                "module.path segments may only contain ASCII letters, digits, `.`, `_`, `+` and `-`",
            ));
        }
    }
    Ok(())
}

impl ModuleRef {
    /// Validates grammar and the reserved `nod/` repo path rule.
    pub fn validate(&self) -> Result<(), NodError> {
        validate_module_path(&self.path)?;
        if self.kind == ModuleKind::RepoPath && self.path.starts_with("nod/") {
            return Err(NodError::config_layer(
                "config.reserved_path",
                format!("repo_path module `{}` must not start with nod/", self.path),
            ));
        }
        Ok(())
    }

    /// Canonical JSON value (`{kind,path}`).
    pub fn to_value(&self) -> Value {
        serde_json::json!({
            "kind": self.kind.as_str(),
            "path": self.path,
        })
    }
}

/// Stored selector keys (all | tag | role | tag+role AND), CFG-4b C15.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    /// Whether the selector selects every system (`all:true`).
    pub all: bool,
    /// Optional tag filter.
    pub tag: Option<String>,
    /// Optional role filter.
    pub role: Option<String>,
}

impl Selector {
    /// Builds the `all` selector.
    pub fn all() -> Self {
        Self {
            all: true,
            tag: None,
            role: None,
        }
    }

    /// Builds a tag selector.
    pub fn tag(tag: impl Into<String>) -> Self {
        Self {
            all: false,
            tag: Some(tag.into()),
            role: None,
        }
    }

    /// Builds a role selector.
    pub fn role(role: impl Into<String>) -> Self {
        Self {
            all: false,
            tag: None,
            role: Some(role.into()),
        }
    }

    /// Builds a tag+role selector (AND).
    pub fn tag_and_role(tag: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            all: false,
            tag: Some(tag.into()),
            role: Some(role.into()),
        }
    }

    /// Parses a selector JSON object, failing on unknown keys and bad shapes.
    pub fn from_json_value(value: &Value) -> Result<Self, NodError> {
        let Some(object) = value.as_object() else {
            return Err(intent_error("scope.selector must be an object"));
        };
        for key in object.keys() {
            if !matches!(key.as_str(), "all" | "tag" | "role") {
                return Err(intent_error(format!(
                    "unknown selector field `{key}` (expected all, tag or role)"
                )));
            }
        }
        let all = match object.get("all") {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(Value::Bool(false)) => {
                return Err(intent_error("selector all must be true when present"))
            }
            Some(_) => return Err(intent_error("selector all must be a boolean")),
        };
        let parse_label = |key: &str| -> Result<Option<String>, NodError> {
            match object.get(key) {
                None => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(intent_error(format!("selector {key} must be a string"))),
            }
        };
        let tag = parse_label("tag")?;
        let role = parse_label("role")?;
        let selector = Self { all, tag, role };
        selector.validate()?;
        Ok(selector)
    }

    /// Validates selector rules (all exclusive with filters; tag/role labels).
    pub fn validate(&self) -> Result<(), NodError> {
        if self.all && (self.tag.is_some() || self.role.is_some()) {
            return Err(intent_error(
                "selector all cannot be combined with tag or role",
            ));
        }
        if !self.all && self.tag.is_none() && self.role.is_none() {
            return Err(intent_error("selector must be all, tag, role or tag+role"));
        }
        if let Some(tag) = &self.tag {
            validate_selector_tag(tag)?;
        }
        if let Some(role) = &self.role {
            validate_selector_role(role)?;
        }
        Ok(())
    }

    /// Canonical JSON value for id hashing (`{all:true}` / `{tag}` / ...).
    pub fn to_value(&self) -> Value {
        let mut map = serde_json::Map::new();
        if self.all {
            map.insert("all".to_string(), Value::Bool(true));
        } else {
            if let Some(tag) = &self.tag {
                map.insert("tag".to_string(), Value::String(tag.clone()));
            }
            if let Some(role) = &self.role {
                map.insert("role".to_string(), Value::String(role.clone()));
            }
        }
        Value::Object(map)
    }
}

fn validate_selector_tag(tag: &str) -> Result<(), NodError> {
    if tag.is_empty()
        || tag
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(intent_error(
            "selector tag must be non-empty without whitespace or control characters",
        ));
    }
    Ok(())
}

fn validate_selector_role(role: &str) -> Result<(), NodError> {
    if role.is_empty() || role.trim() != role {
        return Err(intent_error(
            "selector role must be non-empty without leading/trailing whitespace",
        ));
    }
    if role.len() > 128 {
        return Err(intent_error("selector role must be at most 128 characters"));
    }
    if role.chars().any(char::is_control) {
        return Err(intent_error(
            "selector role must not contain control characters",
        ));
    }
    Ok(())
}

/// Validates a selector label shape (public domain helper).
pub fn validate_selector(selector: &Selector) -> Result<(), NodError> {
    selector.validate()
}

impl Serialize for Selector {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Selector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Selector::from_json_value(&value).map_err(de::Error::custom)
    }
}

impl JsonSchema for Selector {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Selector".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::Selector").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "properties": {
                "all": { "type": "boolean", "const": true },
                "tag": { "type": "string" },
                "role": { "type": "string" }
            },
            "additionalProperties": false
        })
    }
}

/// Snapshot freeze acknowledgment (CFG-4b C12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Freeze {
    /// SHA-256 of canonical compact JSON of the base-view value at P.
    pub base_digest: String,
    /// Elements (lists) or keys (attrsets) removed by the snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<Vec<Value>>,
}

impl Freeze {
    /// Validates the digest format and optional removed list.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.base_digest.len() != 64
            || !self
                .base_digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(intent_error(
                "freeze.base_digest must be 64 lowercase hex characters",
            ));
        }
        Ok(())
    }
}

/// Intent scope: explicit sorted unique systems plus optional stored selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntentScope {
    /// Sorted unique system names in scope (also the resolved selector result).
    pub systems: Vec<String>,
    /// Stored selector as written (v2; loader validates shape only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Selector>,
}

impl IntentScope {
    /// Builds a scope from explicit systems.
    pub fn new(systems: Vec<String>) -> Self {
        Self {
            systems,
            selector: None,
        }
    }

    /// Builds a scope with a stored selector (resolved systems included).
    pub fn with_selector(systems: Vec<String>, selector: Selector) -> Self {
        Self {
            systems,
            selector: Some(selector),
        }
    }
}

/// Optional provenance metadata (template source).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntentProvenance {
    /// Template id that produced the intent.
    pub template: String,
}

/// Shared changed-intent delta between two intent sets (CFG-4d F6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntentSetDelta {
    /// Changed intent ids, sorted by id.
    pub ids: Vec<IntentId>,
    /// Union of scopes of changed intents (before and after), sorted.
    #[serde(default)]
    pub systems: Vec<String>,
    /// Union of target option paths of changed intents, sorted.
    #[serde(default)]
    pub paths: Vec<crate::config_layer::OptionPath>,
}

/// Computes the changed-intent delta shared by `config_gate` and CFG-4d
/// brings (spec §22 F6). An intent changed when its before document differs
/// from its after document (including added/removed documents).
pub fn intent_set_delta(before: &IntentSet, after: &IntentSet) -> IntentSetDelta {
    let mut ids: Vec<IntentId> = Vec::new();
    let mut systems: BTreeSet<String> = BTreeSet::new();
    let mut paths: BTreeSet<crate::config_layer::OptionPath> = BTreeSet::new();
    let mut all_ids: BTreeSet<IntentId> = BTreeSet::new();
    for id in before.documents.keys().chain(after.documents.keys()) {
        all_ids.insert(id.clone());
    }
    for id in all_ids {
        let before_doc = before.get(&id);
        let after_doc = after.get(&id);
        if before_doc == after_doc {
            continue;
        }
        ids.push(id);
        for document in before_doc.into_iter().chain(after_doc) {
            systems.extend(document.scope.systems.iter().cloned());
            if let Some(path) = &document.path {
                paths.insert(path.clone());
            }
        }
    }
    ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    IntentSetDelta {
        ids,
        systems: systems.into_iter().collect(),
        paths: paths.into_iter().collect(),
    }
}

/// One schema-versioned intent document (schema v1 or v2 superset).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct IntentDocument {
    /// Schema version (1 or 2; nod writes the lowest version that fits).
    pub schema_version: u32,
    /// Intent id; equals the file stem.
    pub id: IntentId,
    /// Surface id (`nixos`).
    pub surface: String,
    /// Explicit/resolved system scope and optional stored selector.
    pub scope: IntentScope,
    /// Option path segments (set/add/override only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<crate::config_layer::OptionPath>,
    /// Operation.
    pub op: IntentOp,
    /// Value (set/add/override only; literal or package).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<IntentValue>,
    /// Human reason (1..500 bytes).
    pub reason: String,
    /// Authenticated actor label.
    pub actor: String,
    /// Optional list add order (0..10000, add on lists only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
    /// Optional provenance metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<IntentProvenance>,
    /// Module reference for `exclude-module` (C9).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<ModuleRef>,
    /// Snapshot freeze acknowledgment on collection overrides (C12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freeze: Option<Freeze>,
}

/// Returns the lowest schema version that can encode this document (C1).
pub fn required_schema_version(document: &IntentDocument) -> u32 {
    if document.op == IntentOp::ExcludeModule
        || document.module.is_some()
        || document.freeze.is_some()
        || document.scope.selector.is_some()
        || matches!(document.value, Some(IntentValue::Package(_)))
    {
        INTENT_SCHEMA_V2
    } else {
        INTENT_SCHEMA_VERSION
    }
}

impl IntentDocument {
    /// Parses and validates an intent document from raw JSON.
    pub fn from_json_str(raw: &str) -> Result<Self, NodError> {
        let value = serde_json::from_str::<Value>(raw)
            .map_err(|error| intent_error(format!("invalid intent JSON: {error}")))?;
        Self::from_json_value(&value)
    }

    /// Parses and validates an intent document from a JSON value.
    pub fn from_json_value(value: &Value) -> Result<Self, NodError> {
        let object = value
            .as_object()
            .ok_or_else(|| intent_error("intent document must be a JSON object"))?;
        let allowed = [
            "schema_version",
            "id",
            "surface",
            "scope",
            "path",
            "op",
            "value",
            "reason",
            "actor",
            "order",
            "provenance",
            "module",
            "freeze",
        ];
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(intent_error(format!("unknown field `{key}`")));
            }
        }
        let common_required = [
            "schema_version",
            "id",
            "surface",
            "scope",
            "op",
            "reason",
            "actor",
        ];
        for required in common_required {
            if !object.contains_key(required) {
                return Err(intent_error(format!("missing required field `{required}`")));
            }
        }
        let schema_version = object
            .get("schema_version")
            .and_then(Value::as_u64)
            .filter(|version| *version == 1 || *version == 2)
            .ok_or_else(|| intent_error("schema_version must be 1 or 2"))?
            as u32;
        let id = IntentId::parse(
            object
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| intent_error("id must be a string"))?,
        )?;
        let surface = string_field(object, "surface")?;
        let scope_value = object
            .get("scope")
            .and_then(Value::as_object)
            .ok_or_else(|| intent_error("scope must be an object with systems"))?;
        for key in scope_value.keys() {
            if !matches!(key.as_str(), "systems" | "selector") {
                return Err(intent_error(format!("unknown scope field `{key}`")));
            }
        }
        let systems_value = scope_value
            .get("systems")
            .and_then(Value::as_array)
            .ok_or_else(|| intent_error("scope.systems must be an array"))?;
        let mut systems = Vec::with_capacity(systems_value.len());
        for item in systems_value {
            let name = item
                .as_str()
                .ok_or_else(|| intent_error("scope.systems entries must be strings"))?;
            systems.push(name.to_string());
        }
        let selector = match scope_value.get("selector") {
            None => None,
            Some(value) if schema_version == 1 => {
                let _ = value;
                return Err(intent_error("scope.selector requires schema_version 2"));
            }
            Some(value) => Some(Selector::from_json_value(value)?),
        };
        let scope = IntentScope { systems, selector };
        let op = IntentOp::parse(
            object
                .get("op")
                .and_then(Value::as_str)
                .ok_or_else(|| intent_error("op must be a string"))?,
        )?;
        let path = match object.get("path") {
            None => None,
            Some(value) if schema_version == 1 && op == IntentOp::ExcludeModule => {
                let _ = value;
                return Err(intent_error("exclude-module forbids path"));
            }
            Some(value) => {
                let path_value = value
                    .as_array()
                    .ok_or_else(|| intent_error("path must be an array of segments"))?;
                let mut segments = Vec::with_capacity(path_value.len());
                for item in path_value {
                    let segment = item
                        .as_str()
                        .ok_or_else(|| intent_error("path segments must be strings"))?;
                    segments.push(segment.to_string());
                }
                Some(crate::config_layer::OptionPath::new(segments).map_err(|_| {
                    intent_error("path must be a non-empty list of non-blank segments")
                })?)
            }
        };
        let value = match object.get("value") {
            None => None,
            Some(raw) => Some(IntentValue::from_json_value(raw)?),
        };
        let reason = string_field(object, "reason")?;
        let actor = string_field(object, "actor")?;
        let order = match object.get("order") {
            None => None,
            Some(Value::Number(number)) => Some(
                number
                    .as_u64()
                    .filter(|order| *order <= MAX_ORDER as u64)
                    .ok_or_else(|| intent_error("order must be an integer in 0..10000"))?
                    as u32,
            ),
            Some(_) => return Err(intent_error("order must be an integer in 0..10000")),
        };
        let provenance = match object.get("provenance") {
            None => None,
            Some(value) => {
                let map = value
                    .as_object()
                    .ok_or_else(|| intent_error("provenance must be an object"))?;
                let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                if keys != ["template"] {
                    return Err(intent_error(
                        "provenance must contain exactly the template key",
                    ));
                }
                let template = map
                    .get("template")
                    .and_then(Value::as_str)
                    .ok_or_else(|| intent_error("provenance.template must be a string"))?;
                Some(IntentProvenance {
                    template: template.to_string(),
                })
            }
        };
        let module = match object.get("module") {
            None => None,
            Some(raw) => {
                let map = raw
                    .as_object()
                    .ok_or_else(|| intent_error("module must be an object {kind,path}"))?;
                if map.len() != 2 || !map.contains_key("kind") || !map.contains_key("path") {
                    return Err(intent_error("module must contain exactly kind and path"));
                }
                let kind = ModuleKind::parse(
                    map.get("kind")
                        .and_then(Value::as_str)
                        .ok_or_else(|| intent_error("module.kind must be a string"))?,
                )?;
                let path = map
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| intent_error("module.path must be a string"))?
                    .to_string();
                Some(ModuleRef { kind, path })
            }
        };
        let freeze = match object.get("freeze") {
            None => None,
            Some(raw) => {
                let map = raw
                    .as_object()
                    .ok_or_else(|| intent_error("freeze must be an object"))?;
                for key in map.keys() {
                    if !matches!(key.as_str(), "base_digest" | "removed") {
                        return Err(intent_error(format!("unknown freeze field `{key}`")));
                    }
                }
                let base_digest = map
                    .get("base_digest")
                    .and_then(Value::as_str)
                    .ok_or_else(|| intent_error("freeze.base_digest must be a string"))?
                    .to_string();
                let removed = match map.get("removed") {
                    None => None,
                    Some(Value::Array(items)) => Some(items.clone()),
                    Some(_) => return Err(intent_error("freeze.removed must be an array")),
                };
                Some(Freeze {
                    base_digest,
                    removed,
                })
            }
        };
        let document = Self {
            schema_version,
            id,
            surface,
            scope,
            path,
            op,
            value,
            reason,
            actor,
            order,
            provenance,
            module,
            freeze,
        };
        validate_document(&document)?;
        Ok(document)
    }
}

impl<'de> Deserialize<'de> for IntentDocument {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        IntentDocument::from_json_value(&value).map_err(de::Error::custom)
    }
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> Result<String, NodError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| intent_error(format!("{key} must be a string")))
}

fn valid_system_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Validates every schema v1/v2 constraint on a document.
pub fn validate_document(document: &IntentDocument) -> Result<(), NodError> {
    if document.schema_version != INTENT_SCHEMA_VERSION
        && document.schema_version != INTENT_SCHEMA_V2
    {
        return Err(intent_error("schema_version must be 1 or 2"));
    }
    let required = required_schema_version(document);
    if document.schema_version == INTENT_SCHEMA_VERSION && required != INTENT_SCHEMA_VERSION {
        return Err(intent_error(
            "schema version 1 does not allow v2 features; use schema_version 2",
        ));
    }
    if document.surface != INTENT_SURFACE_NIXOS {
        return Err(intent_error(format!(
            "surface must be `{INTENT_SURFACE_NIXOS}`"
        )));
    }
    let systems = &document.scope.systems;
    if systems.is_empty() {
        return Err(intent_error(
            "scope.systems must be non-empty (explicit systems only)",
        ));
    }
    if systems.iter().any(|name| !valid_system_name(name)) {
        return Err(intent_error(
            "scope.systems entries must be non-empty system names without whitespace or controls",
        ));
    }
    let sorted_unique: BTreeSet<&String> = systems.iter().collect();
    let is_sorted = systems.windows(2).all(|pair| pair[0] < pair[1]);
    if sorted_unique.len() != systems.len() || !is_sorted {
        return Err(intent_error("scope.systems must be sorted and unique"));
    }
    if document.schema_version == INTENT_SCHEMA_VERSION && document.scope.selector.is_some() {
        return Err(intent_error("scope.selector requires schema_version 2"));
    }
    if let Some(selector) = &document.scope.selector {
        validate_selector(selector)?;
    }
    if document.reason.is_empty()
        || document.reason.trim().is_empty()
        || document.reason.len() > MAX_REASON_BYTES
    {
        return Err(intent_error(format!(
            "reason must be 1..{MAX_REASON_BYTES} bytes"
        )));
    }
    if document.actor.trim().is_empty() {
        return Err(intent_error("actor must be a non-empty string"));
    }
    if let Some(order) = document.order {
        if order > MAX_ORDER || document.op != IntentOp::Add {
            return Err(intent_error("order is only allowed for add in 0..10000"));
        }
    }
    if let Some(provenance) = &document.provenance {
        if provenance.template.trim().is_empty() {
            return Err(intent_error(
                "provenance.template must be a non-empty string",
            ));
        }
    }
    match document.op {
        IntentOp::ExcludeModule => {
            let module = document
                .module
                .as_ref()
                .ok_or_else(|| intent_error("exclude-module requires module"))?;
            if document.path.is_some()
                || document.value.is_some()
                || document.order.is_some()
                || document.freeze.is_some()
            {
                return Err(intent_error(
                    "exclude-module forbids path, value, order and freeze",
                ));
            }
            if document.schema_version != INTENT_SCHEMA_V2 {
                return Err(intent_error("exclude-module requires schema_version 2"));
            }
            module.validate()?;
        }
        IntentOp::Set | IntentOp::Add | IntentOp::Override => {
            if document.module.is_some() {
                return Err(intent_error("module is only allowed for exclude-module"));
            }
            let path = document
                .path
                .as_ref()
                .ok_or_else(|| intent_error("path is required for set/add/override"))?;
            if path.is_empty()
                || path
                    .segments()
                    .iter()
                    .any(|segment| segment.trim().is_empty())
            {
                return Err(intent_error(
                    "path must be a non-empty list of non-blank segments",
                ));
            }
            let value = document
                .value
                .as_ref()
                .ok_or_else(|| intent_error("value is required for set/add/override"))?;
            if document.schema_version == INTENT_SCHEMA_VERSION
                && !matches!(value, IntentValue::Literal(_))
            {
                return Err(intent_error("value kind package requires schema_version 2"));
            }
            if let IntentValue::Package(package) = value {
                match document.op {
                    IntentOp::Add if !package.is_list() => {
                        return Err(intent_error(
                            "add package value must be a list of {attr:[...]} objects",
                        ));
                    }
                    IntentOp::Set | IntentOp::Override if package.is_list() => {
                        return Err(intent_error(
                            "set/override package value must be a single {attr:[...]} object",
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(freeze) = &document.freeze {
                if document.op != IntentOp::Override {
                    return Err(intent_error("freeze is only allowed for override"));
                }
                freeze.validate()?;
            }
        }
    }
    Ok(())
}

/// Canonical document JSON value (serialization with optional fields omitted).
pub fn document_value(document: &IntentDocument) -> Result<Value, NodError> {
    serde_json::to_value(document)
        .map_err(|error| intent_error(format!("cannot serialize intent document: {error}")))
}

/// Canonical compact JSON string with recursively sorted object keys.
pub fn canonical_compact_value(value: &Value) -> String {
    let mut out = String::new();
    write_compact(value, &mut out);
    out
}

fn write_compact(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(boolean) => out.push_str(if *boolean { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()))
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                write_compact(item, out);
            }
            out.push('}');
        }
    }
}

fn write_pretty(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                write_pretty(item, indent + 2, out);
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let entry_count = entries.len();
            out.push_str("{\n");
            for (index, (key, item)) in entries.into_iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push_str(": ");
                write_pretty(item, indent + 2, out);
                if index + 1 < entry_count {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
        other => write_compact(other, out),
    }
}

/// Canonical intent bytes: sorted keys, 2-space indent, LF, trailing newline.
pub fn canonical_bytes(document: &IntentDocument) -> Result<Vec<u8>, NodError> {
    validate_document(document)?;
    let value = document_value(document)?;
    let mut out = String::new();
    write_pretty(&value, 0, &mut out);
    out.push('\n');
    Ok(out.into_bytes())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Per-document digest: SHA-256 of canonical bytes.
pub fn document_digest(document: &IntentDocument) -> Result<String, NodError> {
    Ok(sha256_hex(&canonical_bytes(document)?))
}

fn slug_path(path: &crate::config_layer::OptionPath) -> String {
    let mut pieces = Vec::new();
    for segment in path.segments() {
        let mut cleaned = String::new();
        let mut last_dash = false;
        for character in segment.chars() {
            let lower = character.to_ascii_lowercase();
            if lower.is_ascii_alphanumeric() {
                cleaned.push(lower);
                last_dash = false;
            } else if !last_dash {
                cleaned.push('-');
                last_dash = true;
            }
        }
        let cleaned = cleaned.trim_matches('-').to_string();
        if !cleaned.is_empty() {
            pieces.push(cleaned);
        }
    }
    let mut slug = pieces.join("-");
    if slug.is_empty() {
        slug = "path".to_string();
    }
    if slug.len() > 40 {
        slug.truncate(40);
        slug = slug.trim_end_matches('-').to_string();
        if slug.is_empty() {
            slug = "path".to_string();
        }
    }
    slug
}

fn slug_text(text: &str) -> String {
    let mut pieces = Vec::new();
    for raw in text.split('/') {
        let mut cleaned = String::new();
        let mut last_dash = false;
        for character in raw.chars() {
            let lower = character.to_ascii_lowercase();
            if lower.is_ascii_alphanumeric() {
                cleaned.push(lower);
                last_dash = false;
            } else if !last_dash {
                cleaned.push('-');
                last_dash = true;
            }
        }
        let cleaned = cleaned.trim_matches('-').to_string();
        if !cleaned.is_empty() {
            pieces.push(cleaned);
        }
    }
    let mut slug = pieces.join("-");
    if slug.is_empty() {
        slug = "path".to_string();
    }
    if slug.len() > 40 {
        slug.truncate(40);
        slug = slug.trim_end_matches('-').to_string();
        if slug.is_empty() {
            slug = "path".to_string();
        }
    }
    slug
}

/// Deterministic default intent id: v1 formula unchanged for v1 documents;
/// selector ids hash `{op,path|module,selector}` without systems; exclusion
/// ids use `exclude-module-<slug(path)>-<hash>`.
pub fn derive_id(
    op: IntentOp,
    path: &crate::config_layer::OptionPath,
    scope: &IntentScope,
) -> IntentId {
    derive_id_v2(op, Some(path), None, scope)
}

/// Full v2 default id derivation (C9/C18).
pub fn derive_id_v2(
    op: IntentOp,
    path: Option<&crate::config_layer::OptionPath>,
    module: Option<&ModuleRef>,
    scope: &IntentScope,
) -> IntentId {
    let slug = match op {
        IntentOp::ExcludeModule => slug_text(module.map(|m| m.path.as_str()).unwrap_or("path")),
        _ => path.map(slug_path).unwrap_or_else(|| "path".to_string()),
    };
    let payload = if let Some(selector) = &scope.selector {
        let mut map = serde_json::Map::new();
        map.insert("op".to_string(), Value::String(op.as_str().to_string()));
        if let Some(path) = path {
            map.insert(
                "path".to_string(),
                serde_json::to_value(path.segments()).unwrap_or(Value::Null),
            );
        }
        if let Some(module) = module {
            map.insert("module".to_string(), module.to_value());
        }
        map.insert("selector".to_string(), selector.to_value());
        Value::Object(map)
    } else if op == IntentOp::ExcludeModule {
        let mut map = serde_json::Map::new();
        map.insert("op".to_string(), Value::String(op.as_str().to_string()));
        map.insert(
            "module".to_string(),
            module.map(ModuleRef::to_value).unwrap_or(Value::Null),
        );
        map.insert("systems".to_string(), serde_json::json!(scope.systems));
        Value::Object(map)
    } else {
        serde_json::json!({
            "op": op.as_str(),
            "path": path.map(|p| p.segments()).unwrap_or(&[]),
            "systems": scope.systems,
        })
    };
    let canonical = canonical_json(&payload)
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_default();
    let hash = sha256_hex(canonical.as_bytes());
    let id = format!("{op}-{slug}-{}", &hash[..8]);
    IntentId::parse(&id).unwrap_or_else(|_| IntentId(format!("{op}-path-{}", &hash[..8])))
}

/// Set of intents keyed by id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IntentSet {
    /// Documents keyed by id.
    pub documents: BTreeMap<IntentId, IntentDocument>,
}

impl IntentSet {
    /// Empty intent set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a set from documents, rejecting duplicate ids.
    pub fn from_documents(documents: Vec<IntentDocument>) -> Result<Self, NodError> {
        let mut set = Self::new();
        for document in documents {
            validate_document(&document)?;
            if set.set_document(document).is_some() {
                return Err(intent_error("duplicate intent id"));
            }
        }
        Ok(set)
    }

    /// Inserts/replaces a document; returns the previous document.
    pub fn set_document(&mut self, document: IntentDocument) -> Option<IntentDocument> {
        self.documents.insert(document.id.clone(), document)
    }

    /// Looks up a document by id.
    pub fn get(&self, id: &IntentId) -> Option<&IntentDocument> {
        self.documents.get(id)
    }

    /// Iterates documents in id order.
    pub fn iter(&self) -> impl Iterator<Item = (&IntentId, &IntentDocument)> {
        self.documents.iter()
    }

    /// Number of documents.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Ids applied to a system, sorted.
    pub fn expected_markers(&self, system: &str) -> Vec<String> {
        expected_markers(self, system)
    }
}

/// Change requested for one intent.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum IntentChange {
    /// Create/update a document.
    Upsert(IntentDocument),
    /// Delete an existing document by id.
    Retract(IntentId),
}

/// Net file action for one intent file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    /// File did not exist before.
    Created,
    /// File existed and changed.
    Updated,
    /// File was deleted.
    Deleted,
    /// Request matched the existing file/state.
    Unchanged,
}

/// One write operation for an intent file (document absent for delete).
#[derive(Debug, Clone, PartialEq)]
pub struct IntentWrite {
    /// Intent id.
    pub id: IntentId,
    /// Net file action.
    pub action: FileAction,
    /// Document for Created/Updated; `None` for Deleted.
    pub document: Option<IntentDocument>,
}

/// One recorded Git index entry (mode and blob id) for restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    /// Git mode, for example `100644`.
    pub mode: String,
    /// Git blob object id (hex).
    pub blob: String,
}

/// Prior state of one touched intent file for exact restore (A13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteReceiptEntry {
    /// Repository-relative path.
    pub file: String,
    /// Net action performed.
    pub action: FileAction,
    /// Prior working-tree bytes, when a regular file existed.
    #[serde(default)]
    pub previous_bytes: Option<Vec<u8>>,
    /// Prior file mode (permission bits), when a file existed.
    #[serde(default)]
    pub previous_mode: Option<u32>,
    /// Prior index entry, when the path was in the index.
    #[serde(default)]
    pub previous_index: Option<IndexEntry>,
}

/// Receipt allowing byte- and index-exact restore of a written proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteReceipt {
    /// Touched entries in write order.
    pub entries: Vec<WriteReceiptEntry>,
    /// Repository-relative paths staged with `git update-index`.
    #[serde(default)]
    pub staged: Vec<String>,
}

/// One restore failure naming the path and recorded blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFailure {
    /// Repository-relative path.
    pub file: String,
    /// Recorded index blob, when restoring an index entry failed.
    #[serde(default)]
    pub blob: Option<String>,
    /// Bounded failure detail.
    pub detail: String,
}

/// Result of restoring a write receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RestoreReport {
    /// Restored paths.
    #[serde(default)]
    pub restored: Vec<String>,
    /// Failures; non-empty means `config.restore_failed`.
    #[serde(default)]
    pub failures: Vec<RestoreFailure>,
}

impl RestoreReport {
    /// Builds a `config.restore_failed` error naming exact paths/blobs.
    pub fn into_failure_error(&self) -> Option<NodError> {
        if self.failures.is_empty() {
            return None;
        }
        let detail = self
            .failures
            .iter()
            .map(|failure| match &failure.blob {
                Some(blob) => format!("{} (blob {}): {}", failure.file, blob, failure.detail),
                None => format!("{}: {}", failure.file, failure.detail),
            })
            .collect::<Vec<_>>()
            .join("; ");
        Some(NodError::config_layer(
            "config.restore_failed",
            format!("failed to restore intent paths: {detail}"),
        ))
    }
}

/// Report of one applied change (input order).
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedChange {
    /// Intent id.
    pub id: IntentId,
    /// Action taken for this change.
    pub action: FileAction,
    /// Resulting document, if any.
    pub document: Option<IntentDocument>,
}

/// Result of applying changes to an intent set.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedChanges {
    /// Resulting intent set.
    pub set: IntentSet,
    /// Per-input change results.
    pub changes: Vec<AppliedChange>,
    /// Net file writes (final diff from the initial set).
    pub writes: Vec<IntentWrite>,
}

/// Whether a path falls under a reserved option prefix supplied by an adapter.
pub fn is_reserved_path(
    path: &crate::config_layer::OptionPath,
    reserved_prefixes: &[Vec<String>],
) -> bool {
    let segments = path.segments();
    reserved_prefixes.iter().any(|prefix| {
        !prefix.is_empty()
            && prefix.len() <= segments.len()
            && prefix
                .iter()
                .zip(segments.iter())
                .all(|(left, right)| left == right)
    })
}

/// Applies changes, validates documents and claims and returns net writes.
pub fn apply_changes(
    current: &IntentSet,
    changes: &[IntentChange],
    reserved_prefixes: &[Vec<String>],
) -> Result<AppliedChanges, NodError> {
    let mut working = current.clone();
    let mut applied = Vec::with_capacity(changes.len());
    for change in changes {
        match change {
            IntentChange::Upsert(document) => {
                validate_document(document)?;
                if let Some(path) = &document.path {
                    if is_reserved_path(path, reserved_prefixes) {
                        return Err(NodError::config_layer(
                            "config.reserved_path",
                            format!(
                                "path `{}` is reserved by the surface",
                                path.display_dotted()
                            ),
                        ));
                    }
                }
                let action = match working.get(&document.id) {
                    None => FileAction::Created,
                    Some(existing) if existing == document => FileAction::Unchanged,
                    Some(_) => FileAction::Updated,
                };
                working.set_document(document.clone());
                applied.push(AppliedChange {
                    id: document.id.clone(),
                    action,
                    document: Some(document.clone()),
                });
            }
            IntentChange::Retract(id) => {
                if working.get(id).is_none() {
                    return Err(NodError::config_layer(
                        "config.intent_not_found",
                        format!("intent `{id}` does not exist"),
                    ));
                }
                working.documents.remove(id);
                applied.push(AppliedChange {
                    id: id.clone(),
                    action: FileAction::Deleted,
                    document: None,
                });
            }
        }
    }
    check_claims(&working, reserved_prefixes)?;
    for document in working.documents.values() {
        if let Some(path) = &document.path {
            if is_reserved_path(path, reserved_prefixes) {
                return Err(NodError::config_layer(
                    "config.reserved_path",
                    format!(
                        "path `{}` is reserved by the surface",
                        path.display_dotted()
                    ),
                ));
            }
        }
    }
    let mut touched: BTreeSet<IntentId> = BTreeSet::new();
    for change in changes {
        match change {
            IntentChange::Upsert(document) => {
                touched.insert(document.id.clone());
            }
            IntentChange::Retract(id) => {
                touched.insert(id.clone());
            }
        }
    }
    let mut writes = Vec::new();
    for id in touched {
        let before = current.get(&id);
        let after = working.get(&id);
        if before == after {
            continue;
        }
        let action = match (before, after) {
            (None, Some(_)) => FileAction::Created,
            (Some(_), Some(_)) => FileAction::Updated,
            (Some(_), None) => FileAction::Deleted,
            (None, None) => FileAction::Unchanged,
        };
        writes.push(IntentWrite {
            id,
            action,
            document: after.cloned(),
        });
    }
    Ok(AppliedChanges {
        set: working,
        changes: applied,
        writes,
    })
}

/// A12 claim rule: at most one set/override per (surface, path, system).
pub fn check_claims(set: &IntentSet, _reserved_prefixes: &[Vec<String>]) -> Result<(), NodError> {
    let mut claims: BTreeMap<(String, Vec<String>, String), BTreeSet<String>> = BTreeMap::new();
    for document in set.documents.values() {
        if matches!(document.op, IntentOp::Set | IntentOp::Override) {
            let Some(path) = &document.path else {
                continue;
            };
            for system in &document.scope.systems {
                let key = (
                    document.surface.clone(),
                    path.segments().to_vec(),
                    system.clone(),
                );
                claims
                    .entry(key)
                    .or_default()
                    .insert(document.id.as_str().to_string());
            }
        }
    }
    let mut exclusion_claims: BTreeMap<(String, String, String, String), BTreeSet<String>> =
        BTreeMap::new();
    for document in set.documents.values() {
        if document.op == IntentOp::ExcludeModule {
            let Some(module) = &document.module else {
                continue;
            };
            for system in &document.scope.systems {
                let key = (
                    document.surface.clone(),
                    module.kind.as_str().to_string(),
                    module.path.clone(),
                    system.clone(),
                );
                exclusion_claims
                    .entry(key)
                    .or_default()
                    .insert(document.id.as_str().to_string());
            }
        }
    }
    let mut violations = Vec::new();
    for ((surface, path, system), ids) in claims {
        if ids.len() > 1 {
            violations.push(format!(
                "{} on {} for system `{}`: {}",
                surface,
                path.join("."),
                system,
                ids.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    for ((surface, kind, path, system), ids) in exclusion_claims {
        if ids.len() > 1 {
            violations.push(format!(
                "{} exclude-module {}:{} for system `{}`: {}",
                surface,
                kind,
                path,
                system,
                ids.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(NodError::config_layer(
            "config.duplicate_claim",
            format!("duplicate claims: {}", violations.join("; ")),
        ))
    }
}

/// Sorted expected marker ids for one system.
pub fn expected_markers(set: &IntentSet, system: &str) -> Vec<String> {
    let mut ids: Vec<String> = set
        .documents
        .values()
        .filter(|document| document.scope.systems.iter().any(|name| name == system))
        .map(|document| document.id.as_str().to_string())
        .collect();
    ids.sort();
    ids
}

/// Canonical digest of the entire intent set.
pub fn intent_set_digest(set: &IntentSet) -> String {
    let mut payload = serde_json::Map::new();
    for (id, document) in &set.documents {
        if let Ok(value) = document_value(document) {
            payload.insert(id.as_str().to_string(), value);
        }
    }
    let canonical = canonical_compact_value(&Value::Object(payload));
    sha256_hex(canonical.as_bytes())
}

/// SHA-256 of canonical compact JSON of a base value (C12).
pub fn base_digest(value: &Value) -> String {
    sha256_hex(canonical_compact_value(value).as_bytes())
}

/// Computes the base minus removed snapshot for a list or attrset (C14).
pub fn snapshot_remove(
    base: &Value,
    removed: &[Value],
    collection: Collection,
) -> Result<Value, NodError> {
    match collection {
        Collection::List => {
            let items = base.as_array().ok_or_else(|| {
                NodError::config_layer(
                    "config.snapshot_unrepresentable",
                    "base value for remove on a list is not a JSON array",
                )
            })?;
            for item in removed {
                if !items.iter().any(|candidate| candidate == item) {
                    return Err(NodError::config_layer(
                        "config.snapshot_element_absent",
                        format!("list element {} is not present in the base value", item),
                    ));
                }
            }
            Ok(Value::Array(
                items
                    .iter()
                    .filter(|candidate| !removed.iter().any(|item| item == *candidate))
                    .cloned()
                    .collect(),
            ))
        }
        Collection::Attrs => {
            let map = base.as_object().ok_or_else(|| {
                NodError::config_layer(
                    "config.snapshot_unrepresentable",
                    "base value for remove on an attrset is not a JSON object",
                )
            })?;
            let mut keys = BTreeSet::new();
            for item in removed {
                let key = item.as_str().ok_or_else(|| {
                    NodError::config_layer(
                        "config.snapshot_element_absent",
                        "attrset remove keys must be strings",
                    )
                })?;
                if !map.contains_key(key) {
                    return Err(NodError::config_layer(
                        "config.snapshot_element_absent",
                        format!("attrset key `{key}` is not present in the base value"),
                    ));
                }
                keys.insert(key.to_string());
            }
            let mut result = serde_json::Map::new();
            for (key, value) in map {
                if !keys.contains(key) {
                    result.insert(key.clone(), value.clone());
                }
            }
            Ok(Value::Object(result))
        }
        Collection::None | Collection::Record => Err(NodError::config_layer(
            "config.op_mismatch",
            "remove targets list or attrsOf collections only",
        )),
    }
}

/// Option collection classification used by admissibility checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    /// Scalar or unknown structured option (set/override allowed).
    None,
    /// `listOf` option (set refused; add uses mkOrder).
    List,
    /// Attrset collection such as `attrsOf`/`freeform` (set refused; add merges).
    Attrs,
    /// Submodule/record option (set allowed).
    Record,
}

/// Pre-write admissibility observation on the loader-disabled base view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdmissibilityObservation {
    /// Whether the option path resolves to a declared option (or value path
    /// below an attrsOf/freeform leaf).
    pub declared: bool,
    /// Collection classification of the target option.
    pub collection: Collection,
    /// Whether the Nix `type.check` accepts the literal value.
    pub type_accepts: bool,
    /// Highest priority on the base evaluation when available.
    #[serde(default)]
    pub base_priority: Option<i64>,
    /// Definition origin files at the winning base priority.
    #[serde(default)]
    pub blocking_files: Vec<String>,
    /// Declaration origin of the target option (CFG-4d F3/F4).
    #[serde(default)]
    pub declared_in: Option<crate::config_layer::DeclarationOrigin>,
    /// Normalized declaration files (CFG-4d F3/F4).
    #[serde(default)]
    pub declaration_files: Vec<String>,
}

/// Applies pre-write refusals (A8/A9). `base_priority: None` means priority
/// metadata was unavailable and callers fall back to post-write proof.
pub fn admit(
    op: IntentOp,
    _value: &Value,
    observation: &AdmissibilityObservation,
    base_priority: Option<i64>,
    reserved: bool,
) -> Result<(), NodError> {
    if reserved {
        return Err(NodError::config_layer(
            "config.reserved_path",
            "path resolves to a reserved option prefix",
        ));
    }
    if !observation.declared {
        return Err(NodError::config_layer(
            "config.option_not_found",
            "option path is not declared on the in-scope system",
        ));
    }
    match (op, observation.collection) {
        (IntentOp::Set, Collection::List | Collection::Attrs) => {
            return Err(NodError::config_layer(
                "config.op_mismatch",
                "set cannot target a list or attrs collection because Nix merges it; use add or override",
            ));
        }
        (IntentOp::Add, Collection::None) => {
            return Err(NodError::config_layer(
                "config.op_mismatch",
                "add targets lists or attrsOf collections; use set or override",
            ));
        }
        (IntentOp::Add, Collection::Record) => {
            return Err(NodError::config_layer(
                "config.op_mismatch",
                "add cannot target a submodule record; use set",
            ));
        }
        _ => {}
    }
    if !observation.type_accepts {
        return Err(NodError::config_layer(
            "config.value_type_mismatch",
            "value does not satisfy the option type check",
        ));
    }
    if let Some(priority) = base_priority {
        let files = observation.blocking_files.join(", ");
        if priority <= 50 && matches!(op, IntentOp::Set | IntentOp::Override) {
            return Err(NodError::config_layer(
                "config.locked_by_hand",
                format!("value is locked by hand at priority {priority} ({files})"),
            ));
        }
        if op == IntentOp::Set && priority < 100 && priority > 50 {
            return Err(NodError::config_layer(
                "config.shadowed_by_hand",
                format!("value is set by hand at priority {priority} ({files})"),
            ));
        }
    }
    Ok(())
}

/// Verifies an `add` preserved all base list elements or attrs keys.
pub fn verify_add_preserved(
    base: Option<&Value>,
    candidate: &Value,
    collection: Collection,
) -> bool {
    let Some(base) = base else {
        return true;
    };
    if base.is_null() {
        return true;
    }
    match collection {
        Collection::None | Collection::Record => true,
        Collection::List => {
            let (Some(base_items), Some(candidate_items)) = (base.as_array(), candidate.as_array())
            else {
                return false;
            };
            for item in base_items {
                let base_count = base_items.iter().filter(|other| *other == item).count();
                let candidate_count = candidate_items
                    .iter()
                    .filter(|other| *other == item)
                    .count();
                if candidate_count < base_count {
                    return false;
                }
            }
            true
        }
        Collection::Attrs => {
            let (Some(base_map), Some(candidate_map)) = (base.as_object(), candidate.as_object())
            else {
                return false;
            };
            base_map
                .iter()
                .all(|(key, value)| candidate_map.get(key) == Some(value))
        }
    }
}

/// I3 three-way closure attribution (A15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClosureAttribution {
    /// Base and candidate `drvPath` are equal.
    Unchanged,
    /// Candidate equals the loader-disabled control but differs from base.
    SourceCoupling,
    /// Candidate differs from the control on a system with marker `[]`.
    CrossSystemReference,
    /// Closure difference attributed to hand-written content (CFG-4c E10).
    HandChange,
    /// Closure difference attributed to an unintended intent effect (CFG-4c
    /// E10).
    UnintendedEffect,
    /// Attribution could not be established.
    Unevaluated(ProofReason),
}

/// Classifies out-of-scope closure changes from base B, candidate C and
/// loader-disabled control V paths (A15).
pub fn attribute_closure(
    base: Option<&str>,
    candidate: Option<&str>,
    control: Option<&str>,
    marker_empty: bool,
) -> ClosureAttribution {
    let (Some(base), Some(candidate), Some(control)) = (base, candidate, control) else {
        return ClosureAttribution::Unevaluated(ProofReason::new("closure_evaluation_failed"));
    };
    if base.is_empty() || candidate.is_empty() || control.is_empty() {
        return ClosureAttribution::Unevaluated(ProofReason::new("closure_evaluation_failed"));
    }
    if base == candidate {
        return ClosureAttribution::Unchanged;
    }
    if candidate == control {
        return ClosureAttribution::SourceCoupling;
    }
    if marker_empty {
        ClosureAttribution::CrossSystemReference
    } else {
        ClosureAttribution::Unevaluated(ProofReason::new("out_of_scope_intent_effect"))
    }
}

/// Proposal outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposeOutcome {
    /// Proof passed and files/index were kept.
    Kept,
    /// Proof passed in dry-run and files/index were restored.
    DryRun,
    /// Proof failed or the attempt was reverted (or dry-run proof failed).
    Reverted,
    /// Requested change equals the existing intent set; nothing written.
    NoChange,
}

/// Write-gate decision (A17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateDecision {
    /// Required gates evaluated for a CFG-3 write.
    pub required: Vec<String>,
    /// Whether every required gate is satisfied.
    pub satisfied: bool,
    /// Blocking proof failures; empty when satisfied.
    #[serde(default)]
    pub blocking: Vec<ProofFailure>,
}

fn proof_failure(level: &str, result: &ProofResult, system: Option<&str>) -> Option<ProofFailure> {
    match result {
        ProofResult::Proven => None,
        ProofResult::Failed { failures } => {
            Some(failures.first().cloned().unwrap_or_else(|| ProofFailure {
                code: format!("{level}_failed"),
                detail: format!("proof level `{level}` failed"),
                system: system.map(str::to_string),
                path: None,
            }))
        }
        ProofResult::Unprovable { reason } | ProofResult::NotEvaluated { reason } => {
            Some(ProofFailure {
                code: reason.code.clone(),
                detail: reason.detail.clone().unwrap_or_else(|| {
                    format!("proof level `{level}` is not proven: {}", reason.code)
                }),
                system: system.map(str::to_string),
                path: None,
            })
        }
    }
}

/// Extra CFG-4b write-gate conditions beyond the A17 proof levels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateExtras {
    /// Whether an unconfirmed non-empty exclusion fallout blocks the write.
    pub fallout_unconfirmed: bool,
    /// Whether selector resolution changed after write (unstable).
    pub selector_resolution_unstable: bool,
    /// Whether the CFG-4c adopt equivalence gate failed.
    pub adopt_not_equivalent: bool,
}

/// Computes the CFG-3 write gate from a full check report and resolved
/// in-scope systems (A17). I3 and out-of-scope level 4 are reported in the
/// check report but are gated at apply later (CFG-4).
pub fn write_gate(report: &CheckReport, in_scope: &[String]) -> GateDecision {
    write_gate_with_extras(report, in_scope, &GateExtras::default())
}

/// Computes the CFG-4b write gate: A17 levels plus fallout confirmation and
/// selector-resolution stability (C22).
pub fn write_gate_with_extras(
    report: &CheckReport,
    in_scope: &[String],
    extras: &GateExtras,
) -> GateDecision {
    let required = vec![
        "schema_syntax".to_string(),
        "structural".to_string(),
        "value_paired".to_string(),
        "isolation_target_path".to_string(),
        "full_systems".to_string(),
        "fallout_confirmation".to_string(),
        "selector_resolution_stable".to_string(),
        "adopt_equivalent".to_string(),
    ];
    let mut blocking = Vec::new();
    for (level, result) in [
        ("schema_syntax", &report.proof.schema_syntax),
        ("structural", &report.proof.structural),
        ("value_paired", &report.proof.value_paired),
    ] {
        if let Some(failure) = proof_failure(level, result, None) {
            blocking.push(failure);
        }
    }
    match &report.proof.isolation_target_path {
        ProofResult::Proven => {}
        ProofResult::NotEvaluated { reason }
            if reason.code == "no_out_of_scope_systems" || reason.code == "no_explicit_scope" => {}
        other => {
            if let Some(failure) = proof_failure("isolation_target_path", other, None) {
                blocking.push(failure);
            }
        }
    }
    if in_scope.is_empty() {
        blocking.push(ProofFailure {
            code: "empty_scope".to_string(),
            detail: "no in-scope systems were resolved".to_string(),
            system: None,
            path: None,
        });
    }
    for name in in_scope {
        let Some(system) = report
            .systems
            .iter()
            .find(|entry| &entry.system.name == name)
        else {
            blocking.push(ProofFailure {
                code: "full_systems".to_string(),
                detail: format!("in-scope system `{name}` is missing from the check report"),
                system: Some(name.clone()),
                path: None,
            });
            continue;
        };
        if let Some(failure) = proof_failure("full_systems", &system.proof.full_systems, Some(name))
        {
            blocking.push(failure);
        }
    }
    if extras.fallout_unconfirmed {
        blocking.push(ProofFailure {
            code: "fallout_unconfirmed".to_string(),
            detail: "exclusion fallout is non-empty; pass --confirm-fallout to confirm".to_string(),
            system: None,
            path: None,
        });
    }
    if extras.selector_resolution_unstable {
        blocking.push(ProofFailure {
            code: "selector_resolution_unstable".to_string(),
            detail: "selector resolution after write differs from the proposal resolution"
                .to_string(),
            system: None,
            path: None,
        });
    }
    if extras.adopt_not_equivalent {
        blocking.push(ProofFailure {
            code: crate::config_layer::reason::ADOPT_NOT_EQUIVALENT.to_string(),
            detail: "adopt equivalence failed: value at Q differs from P or a discovered system's toplevel drvPath/assertions changed beyond source coupling".to_string(),
            system: None,
            path: None,
        });
    }
    GateDecision {
        required,
        satisfied: blocking.is_empty(),
        blocking,
    }
}

/// Inputs to the canonical proposal digest (A21).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalDigestInput {
    /// Digest of pre-write base source snapshot P.
    pub base_digest: String,
    /// Digest of `flake.lock` bytes (or `"none"`).
    pub lock_digest: String,
    /// Digest of the resulting intent set.
    pub intent_set_digest: String,
    /// Loader version marker (or `"none"`).
    pub loader_version: String,
    /// Resolved scope: system -> applied intent ids (sorted).
    pub resolved_scope: BTreeMap<String, Vec<String>>,
    /// Digest of the evaluator environment.
    pub environment_digest: String,
}

/// Canonical proposal digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProposalDigest(String);

impl ProposalDigest {
    /// Computes the canonical SHA-256 proposal digest.
    pub fn compute(input: &ProposalDigestInput) -> Self {
        let value = serde_json::json!({
            "base_digest": input.base_digest,
            "lock_digest": input.lock_digest,
            "intent_set_digest": input.intent_set_digest,
            "loader_version": input.loader_version,
            "resolved_scope": input.resolved_scope,
            "environment_digest": input.environment_digest,
        });
        let canonical = canonical_compact_value(&value);
        Self(sha256_hex(canonical.as_bytes()))
    }

    /// Digest hex string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProposalDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl JsonSchema for ProposalDigest {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ProposalDigest".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::ProposalDigest").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Canonical SHA-256 digest of the proposal inputs."
        })
    }
}

/// Computes a proposal digest from its canonical inputs.
pub fn compute_proposal_digest(input: &ProposalDigestInput) -> ProposalDigest {
    ProposalDigest::compute(input)
}

/// Loader version/digest summary in a proposal report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoaderSummary {
    /// Detected loader version marker (`"1"` for canonical loader v1).
    #[serde(default)]
    pub version: Option<String>,
    /// SHA-256 digest of the embedded/detected loader file.
    #[serde(default)]
    pub digest: Option<String>,
}

/// Readable Nix preview included in a proposal report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PreviewSummary {
    /// Rendered Nix preview.
    pub nix: String,
    /// Whether redaction changed the preview text.
    pub redacted: bool,
}

/// Final Git index state of a proposal attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IndexSummary {
    /// Whether touched intent paths remain staged.
    pub staged: bool,
    /// Whether touched intent paths were restored to their prior bytes/index.
    pub restored: bool,
}

/// One exclusion fallout report (C10/C11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExclusionFallout {
    /// Exclusion intent id.
    pub id: IntentId,
    /// Excluded module reference.
    pub module: ModuleRef,
    /// Module files removed under disabled nodes (bounded).
    #[serde(default)]
    pub removed_modules: Vec<String>,
    /// Whether the removed module list was truncated.
    #[serde(default)]
    pub removed_modules_truncated: bool,
    /// Option paths present in the base view and absent in the candidate (bounded).
    #[serde(default)]
    pub removed_options: Vec<crate::config_layer::OptionPath>,
    /// Total number of removed options.
    #[serde(default)]
    pub removed_options_count: u64,
    /// Whether the removed options list was truncated.
    #[serde(default)]
    pub removed_options_truncated: bool,
}

impl ExclusionFallout {
    /// Whether this fallout is non-empty (requires confirmation, C11).
    pub fn is_empty(&self) -> bool {
        self.removed_options_count == 0 && self.removed_modules.len() <= 1
    }
}

/// Drift finding reported by check/propose (C14/C18); never blocks writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DriftFinding {
    /// Finding kind (`snapshot_stale` or `selector_drift`).
    pub kind: String,
    /// Intent id.
    pub id: IntentId,
    /// Affected system, for snapshot findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Added values/keys or selector systems.
    #[serde(default)]
    pub added: Vec<Value>,
    /// Removed selector systems.
    #[serde(default)]
    pub removed: Vec<Value>,
    /// Removed snapshot elements/keys no longer present in the base.
    #[serde(default)]
    pub dropped_by_base: Vec<Value>,
}

/// Resolution of one stored selector into explicit systems (C16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectorResolution {
    /// Intent id.
    pub id: IntentId,
    /// Stored selector.
    pub selector: Selector,
    /// Resolved sorted unique systems.
    pub systems: Vec<String>,
}

/// Computes a selector drift finding against the stored resolved systems.
pub fn selector_drift_finding(
    document: &IntentDocument,
    resolved_systems: &[String],
) -> Option<DriftFinding> {
    let selector = document.scope.selector.as_ref()?;
    let stored: BTreeSet<&String> = document.scope.systems.iter().collect();
    let current: BTreeSet<&String> = resolved_systems.iter().collect();
    let added: Vec<Value> = current
        .difference(&stored)
        .map(|name| Value::String((*name).clone()))
        .collect();
    let removed: Vec<Value> = stored
        .difference(&current)
        .map(|name| Value::String((*name).clone()))
        .collect();
    if added.is_empty() && removed.is_empty() {
        return None;
    }
    let _ = selector;
    Some(DriftFinding {
        kind: "selector_drift".to_string(),
        id: document.id.clone(),
        system: None,
        added,
        removed,
        dropped_by_base: Vec::new(),
    })
}

fn snapshot_finding_for(
    document: &IntentDocument,
    system: &str,
    current_base: &Value,
) -> Option<DriftFinding> {
    let freeze = document.freeze.as_ref()?;
    if base_digest(current_base) == freeze.base_digest {
        return None;
    }
    let removed: &[Value] = freeze.removed.as_deref().unwrap_or(&[]);
    let stored = document.value.as_ref().map(IntentValue::data)?;
    let removed_set: Vec<&Value> = removed.iter().collect();
    let (added, dropped): (Vec<Value>, Vec<Value>) = match (current_base, stored) {
        (Value::Array(current), Value::Array(stored)) => {
            let added = current
                .iter()
                .filter(|item| {
                    !stored.iter().any(|stored_item| stored_item == *item)
                        && !removed_set.contains(item)
                })
                .cloned()
                .collect();
            let dropped = removed
                .iter()
                .filter(|item| !current.iter().any(|current_item| current_item == *item))
                .cloned()
                .collect();
            (added, dropped)
        }
        (Value::Object(current), Value::Object(stored)) => {
            let added = current
                .iter()
                .filter(|(key, _)| {
                    !stored.contains_key(*key)
                        && !removed_set
                            .iter()
                            .any(|removed_item| removed_item.as_str() == Some(key.as_str()))
                })
                .map(|(key, _)| Value::String(key.clone()))
                .collect();
            let dropped = removed
                .iter()
                .filter(|item| item.as_str().is_some_and(|key| !current.contains_key(key)))
                .cloned()
                .collect();
            (added, dropped)
        }
        _ => (Vec::new(), Vec::new()),
    };
    Some(DriftFinding {
        kind: "snapshot_stale".to_string(),
        id: document.id.clone(),
        system: Some(system.to_string()),
        added: added.into_iter().take(64).collect(),
        removed: Vec::new(),
        dropped_by_base: dropped.into_iter().take(64).collect(),
    })
}

/// Derives all drift findings for an intent set from current selector
/// resolutions and current base values (`(id, system) -> base value`).
pub fn drift_findings(
    set: &IntentSet,
    resolved: &BTreeMap<IntentId, Vec<String>>,
    bases: &BTreeMap<(IntentId, String), Value>,
) -> Vec<DriftFinding> {
    let mut findings = Vec::new();
    for (id, document) in &set.documents {
        if let Some(resolved_systems) = resolved.get(id) {
            if let Some(finding) = selector_drift_finding(document, resolved_systems) {
                findings.push(finding);
            }
        }
        if document.freeze.is_some() {
            for ((base_id, system), base) in bases {
                if base_id == id {
                    if let Some(finding) = snapshot_finding_for(document, system, base) {
                        findings.push(finding);
                    }
                }
            }
        }
    }
    findings
}

/// One proposed change in a proposal report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProposeChangeReport {
    /// Intent id.
    pub id: IntentId,
    /// Operation token (`set`, `add`, `override`, `exclude-module` or `retract`).
    pub op: String,
    /// Option path segments (set/add/override).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<crate::config_layer::OptionPath>,
    /// Module reference (exclude-module).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<ModuleRef>,
    /// Explicit/resolved system scope.
    pub systems: Vec<String>,
    /// Repository-relative intent file path.
    pub file: String,
    /// Net file action.
    pub file_action: FileAction,
    /// Canonical document digest (for retract: the removed document's digest).
    pub digest: String,
}

/// Complete proposal report (spec §18 DTOs + CFG-4b extensions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProposeReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Proposal outcome.
    pub outcome: ProposeOutcome,
    /// Requested changes in input order.
    pub changes: Vec<ProposeChangeReport>,
    /// Canonical digest of the resulting intent set.
    pub intent_set_digest: String,
    /// Canonical proposal digest (A21).
    pub proposal_digest: ProposalDigest,
    /// Loader version/digest summary.
    pub loader: LoaderSummary,
    /// Full check report proving the attempted change.
    pub check: CheckReport,
    /// Rendered Nix preview.
    pub preview: PreviewSummary,
    /// Write gate decision (A17 + CFG-4b extras).
    pub gate: GateDecision,
    /// Git index final state.
    pub index: IndexSummary,
    /// CFG-4a evidence summary: recorded/committable flags and reason.
    #[serde(default)]
    pub evidence: crate::config_workspace::EvidenceSummary,
    /// CFG-4a: commit revision undone by this proposal, when `undo` was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_of: Option<String>,
    /// CFG-4b: exclusion fallout reports for this proposal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallout: Vec<ExclusionFallout>,
    /// CFG-4b: drift findings reported (non-blocking for touched intents).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<DriftFinding>,
    /// CFG-4b: selector resolutions recorded for this proposal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selector_resolutions: Vec<SelectorResolution>,
    /// CFG-4d non-blocking repo-alternative findings (on by default).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preference: Vec<crate::config_brings::RepoAlternative>,
}

/// Canonical environment digest used in [`ProposalDigestInput`].
pub fn environment_digest(environment: &crate::config_layer::EvalEnvironment) -> String {
    let value = serde_json::to_value(environment).unwrap_or(Value::Null);
    let canonical = canonical_compact_value(&value);
    sha256_hex(canonical.as_bytes())
}

/// Finds the highest-priority proof result for one system (helper for tests).
pub fn system_report<'a>(report: &'a CheckReport, system: &str) -> Option<&'a SystemCheckReport> {
    report
        .systems
        .iter()
        .find(|entry| entry.system.name == system)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_layer::{
        CheckStatus, EvalEnvironment, EvalLimits, OptionPath, ProofLevels, SourceSummary,
        UntrackedSummary,
    };

    fn path(segments: &[&str]) -> OptionPath {
        OptionPath::new(segments.iter().map(|segment| segment.to_string())).unwrap()
    }

    fn doc(id: &str, path_segments: &[&str], op: IntentOp, data: Value) -> IntentDocument {
        IntentDocument {
            schema_version: 1,
            id: IntentId::parse(id).unwrap(),
            surface: INTENT_SURFACE_NIXOS.to_string(),
            scope: IntentScope::new(vec!["device".to_string()]),
            path: Some(path(path_segments)),
            op,
            value: Some(IntentValue::literal(data)),
            reason: "test reason".to_string(),
            actor: "user:test".to_string(),
            order: None,
            provenance: None,
            module: None,
            freeze: None,
        }
    }

    fn scope(systems: &[&str]) -> IntentScope {
        IntentScope::new(systems.iter().map(|name| name.to_string()).collect())
    }

    #[test]
    fn schema_validation_rejects_bad_documents() {
        let good = doc("set-bool", &["a", "b"], IntentOp::Set, Value::Bool(true));
        validate_document(&good).unwrap();
        let raw = String::from_utf8(canonical_bytes(&good).unwrap()).unwrap();
        assert_eq!(IntentDocument::from_json_str(&raw).unwrap(), good);

        let mut bad = good.clone();
        bad.schema_version = 3;
        assert_eq!(
            code(&validate_document(&bad).unwrap_err()),
            "config.intent_invalid"
        );
        let mut bad = good.clone();
        bad.surface = "darwin".into();
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.scope = scope(&[]);
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.scope = scope(&["b", "a"]);
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.scope = scope(&["a", "a"]);
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.reason = "".into();
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.reason = "x".repeat(501);
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.actor = "  ".into();
        assert!(validate_document(&bad).is_err());
        let mut bad = good.clone();
        bad.order = Some(10);
        assert!(validate_document(&bad).is_err());
        let mut add = doc("add-x", &["a"], IntentOp::Add, Value::Array(vec![]));
        add.order = Some(0);
        validate_document(&add).unwrap();
        add.order = Some(10_001);
        assert!(validate_document(&add).is_err());

        for raw in [
            "{}",
            r#"{"schema_version":1}"#,
            r#"{"schema_version":1,"id":"a","surface":"nixos","scope":{"systems":["device"]},"path":["a"],"op":"set","value":{"kind":"package","data":"x"},"reason":"r","actor":"a"}"#,
            r#"{"schema_version":1,"id":"a","surface":"nixos","scope":{"systems":["device"]},"path":["a"],"op":"set","value":{"kind":"literal","data":true},"reason":"r","actor":"a","extra":1}"#,
        ] {
            assert!(IntentDocument::from_json_str(raw).is_err(), "raw: {raw}");
        }
    }

    fn code(error: &NodError) -> &str {
        match error {
            NodError::ConfigLayer { code, .. } => code,
            _ => "<other>",
        }
    }

    #[test]
    fn proposal_value_kind_is_refused_explicitly() {
        let error = IntentValue::from_proposal_value(&serde_json::json!({
            "kind": "package",
            "data": "x"
        }))
        .unwrap_err();
        assert_eq!(code(&error), "config.value_kind_unsupported");
        let ok = IntentValue::from_proposal_value(&serde_json::json!({
            "kind": "literal",
            "data": [1, 2]
        }))
        .unwrap();
        assert_eq!(ok.data(), &serde_json::json!([1, 2]));
    }

    #[test]
    fn canonical_bytes_are_stable_and_sorted() {
        let document = doc("set-bool", &["z", "a"], IntentOp::Set, Value::Bool(true));
        let bytes = canonical_bytes(&document).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.ends_with('\n'));
        assert!(!text.ends_with("\n\n"));
        let expected_keys = [
            "\"actor\"",
            "\"id\"",
            "\"op\"",
            "\"path\"",
            "\"reason\"",
            "\"schema_version\"",
            "\"scope\"",
            "\"surface\"",
            "\"value\"",
        ];
        let mut last = 0;
        for key in expected_keys {
            let position = text.find(key).expect("key in canonical bytes");
            assert!(position >= last, "key {key} out of order");
            last = position;
        }
        assert_eq!(canonical_bytes(&document).unwrap(), bytes);
        let parsed = IntentDocument::from_json_str(&text).unwrap();
        assert_eq!(parsed, document);
        assert_eq!(canonical_bytes(&parsed).unwrap(), bytes);
        // 2-space indentation.
        assert!(text.contains("\n  \"actor\": \"user:test\",\n"));
    }

    #[test]
    fn derive_id_is_deterministic_and_slug_safe() {
        let p = path(&["nod", "deviceProfile", "containers", "app", "enable"]);
        let s = scope(&["device"]);
        let id = derive_id(IntentOp::Set, &p, &s);
        assert_eq!(id.as_str(), derive_id(IntentOp::Set, &p, &s).as_str());
        assert!(id
            .as_str()
            .starts_with("set-nod-deviceprofile-containers-app-"));
        assert!(id.as_str().len() <= 63);
        let other_scope = scope(&["other"]);
        assert_ne!(id, derive_id(IntentOp::Set, &p, &other_scope));
        assert_ne!(id, derive_id(IntentOp::Add, &p, &s));
        let weird = path(&["a.b", "***", "Keep Me"]);
        let weird_id = derive_id(IntentOp::Override, &weird, &s);
        assert!(IntentId::parse(weird_id.as_str()).is_ok());
        assert!(weird_id.as_str().contains("a-b"));
    }

    #[test]
    fn claims_allow_many_adds_and_refuse_two_sets() {
        let mut set = IntentSet::new();
        set.set_document(doc("set-a", &["x"], IntentOp::Set, Value::Bool(true)));
        check_claims(&set, &[]).unwrap();
        set.set_document(doc(
            "add-1",
            &["l"],
            IntentOp::Add,
            serde_json::json!(["a"]),
        ));
        set.set_document(doc(
            "add-2",
            &["l"],
            IntentOp::Add,
            serde_json::json!(["b"]),
        ));
        check_claims(&set, &[]).unwrap();
        set.set_document(doc(
            "override-a",
            &["x"],
            IntentOp::Override,
            Value::Bool(false),
        ));
        let error = check_claims(&set, &[]).unwrap_err();
        assert_eq!(code(&error), "config.duplicate_claim");

        // Different systems do not collide.
        let mut other = doc("set-b", &["x"], IntentOp::Set, Value::Bool(true));
        other.scope = scope(&["other"]);
        set.set_document(other);
        let error = check_claims(&set, &[]).unwrap_err();
        assert_eq!(code(&error), "config.duplicate_claim");
    }

    #[test]
    fn apply_changes_handles_create_update_unchanged_retract() {
        let current = IntentSet::new();
        let a = doc("set-a", &["x"], IntentOp::Set, Value::Bool(true));
        let applied = apply_changes(&current, &[IntentChange::Upsert(a.clone())], &[]).unwrap();
        assert_eq!(applied.changes[0].action, FileAction::Created);
        assert_eq!(applied.writes.len(), 1);
        assert_eq!(applied.writes[0].action, FileAction::Created);
        assert_eq!(applied.set.expected_markers("device"), vec!["set-a"]);

        let no_change =
            apply_changes(&applied.set, &[IntentChange::Upsert(a.clone())], &[]).unwrap();
        assert_eq!(no_change.changes[0].action, FileAction::Unchanged);
        assert!(no_change.writes.is_empty());

        let mut updated = a.clone();
        updated.value = Some(IntentValue::literal(Value::Bool(false)));
        let change =
            apply_changes(&applied.set, &[IntentChange::Upsert(updated.clone())], &[]).unwrap();
        assert_eq!(change.changes[0].action, FileAction::Updated);
        assert_eq!(change.writes[0].action, FileAction::Updated);

        let retracted =
            apply_changes(&change.set, &[IntentChange::Retract(a.id.clone())], &[]).unwrap();
        assert_eq!(retracted.changes[0].action, FileAction::Deleted);
        assert_eq!(retracted.writes[0].action, FileAction::Deleted);
        assert!(retracted.writes[0].document.is_none());

        let error = apply_changes(&retracted.set, &[IntentChange::Retract(a.id)], &[]).unwrap_err();
        assert_eq!(code(&error), "config.intent_not_found");
    }

    #[test]
    fn apply_changes_refuses_reserved_paths() {
        let reserved = vec![vec!["nod".to_string(), "intents".to_string()]];
        let bad = doc(
            "set-reserved",
            &["nod", "intents", "enable"],
            IntentOp::Set,
            Value::Bool(false),
        );
        let error =
            apply_changes(&IntentSet::new(), &[IntentChange::Upsert(bad)], &reserved).unwrap_err();
        assert_eq!(code(&error), "config.reserved_path");
    }

    #[test]
    fn admissibility_truth_table() {
        let obs = |declared, collection, type_accepts| AdmissibilityObservation {
            declared,
            collection,
            type_accepts,
            base_priority: Some(100),
            blocking_files: vec!["hand.nix".into()],
            declared_in: None,
            declaration_files: Vec::new(),
        };
        let value = Value::Bool(true);
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(false, Collection::None, true),
                    Some(100),
                    false
                )
                .unwrap_err()
            ),
            "config.option_not_found"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(true, Collection::None, true),
                    Some(100),
                    true
                )
                .unwrap_err()
            ),
            "config.reserved_path"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(true, Collection::List, true),
                    Some(100),
                    false
                )
                .unwrap_err()
            ),
            "config.op_mismatch"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(true, Collection::Attrs, true),
                    Some(100),
                    false
                )
                .unwrap_err()
            ),
            "config.op_mismatch"
        );
        admit(
            IntentOp::Set,
            &value,
            &obs(true, Collection::Record, true),
            Some(100),
            false,
        )
        .unwrap();
        admit(
            IntentOp::Add,
            &value,
            &obs(true, Collection::List, true),
            Some(100),
            false,
        )
        .unwrap();
        admit(
            IntentOp::Add,
            &value,
            &obs(true, Collection::Attrs, true),
            Some(100),
            false,
        )
        .unwrap();
        assert_eq!(
            code(
                &admit(
                    IntentOp::Add,
                    &value,
                    &obs(true, Collection::None, true),
                    Some(100),
                    false
                )
                .unwrap_err()
            ),
            "config.op_mismatch"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Add,
                    &value,
                    &obs(true, Collection::Record, true),
                    Some(100),
                    false
                )
                .unwrap_err()
            ),
            "config.op_mismatch"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(true, Collection::None, false),
                    Some(100),
                    false
                )
                .unwrap_err()
            ),
            "config.value_type_mismatch"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(true, Collection::None, true),
                    Some(50),
                    false
                )
                .unwrap_err()
            ),
            "config.locked_by_hand"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Override,
                    &value,
                    &obs(true, Collection::None, true),
                    Some(50),
                    false
                )
                .unwrap_err()
            ),
            "config.locked_by_hand"
        );
        assert_eq!(
            code(
                &admit(
                    IntentOp::Set,
                    &value,
                    &obs(true, Collection::None, true),
                    Some(90),
                    false
                )
                .unwrap_err()
            ),
            "config.shadowed_by_hand"
        );
        admit(
            IntentOp::Override,
            &value,
            &obs(true, Collection::None, true),
            Some(90),
            false,
        )
        .unwrap();
        admit(
            IntentOp::Set,
            &value,
            &obs(true, Collection::None, true),
            Some(100),
            false,
        )
        .unwrap();
        admit(
            IntentOp::Set,
            &value,
            &obs(true, Collection::None, true),
            None,
            false,
        )
        .unwrap();
        admit(
            IntentOp::Add,
            &value,
            &obs(true, Collection::List, true),
            Some(50),
            false,
        )
        .unwrap();
    }

    #[test]
    fn add_preserves_base_elements_and_attrs() {
        let base_list = serde_json::json!(["a", "b"]);
        assert!(verify_add_preserved(
            Some(&base_list),
            &serde_json::json!(["a", "b", "c"]),
            Collection::List
        ));
        assert!(!verify_add_preserved(
            Some(&base_list),
            &serde_json::json!(["b", "c"]),
            Collection::List
        ));
        // Multiset preservation.
        assert!(!verify_add_preserved(
            Some(&serde_json::json!(["a", "a"])),
            &serde_json::json!(["a"]),
            Collection::List
        ));
        let base_attrs = serde_json::json!({"a": 1, "b": 2});
        assert!(verify_add_preserved(
            Some(&base_attrs),
            &serde_json::json!({"a": 1, "b": 2, "c": 3}),
            Collection::Attrs
        ));
        assert!(!verify_add_preserved(
            Some(&base_attrs),
            &serde_json::json!({"a": 1}),
            Collection::Attrs
        ));
        assert!(verify_add_preserved(
            None,
            &serde_json::json!([]),
            Collection::List
        ));
    }

    #[test]
    fn closure_attribution_truth_table() {
        assert_eq!(
            attribute_closure(Some("drv-a"), Some("drv-a"), Some("drv-a"), true),
            ClosureAttribution::Unchanged
        );
        assert_eq!(
            attribute_closure(Some("drv-a"), Some("drv-b"), Some("drv-b"), true),
            ClosureAttribution::SourceCoupling
        );
        assert_eq!(
            attribute_closure(Some("drv-a"), Some("drv-b"), Some("drv-a"), true),
            ClosureAttribution::CrossSystemReference
        );
        match attribute_closure(Some("drv-a"), Some("drv-b"), Some("drv-a"), false) {
            ClosureAttribution::Unevaluated(reason) => {
                assert_eq!(reason.code, "out_of_scope_intent_effect")
            }
            other => panic!("unexpected attribution: {other:?}"),
        }
        for (base, candidate, control) in [
            (None, Some("b"), Some("b")),
            (Some("a"), None, Some("b")),
            (Some("a"), Some("b"), None),
            (Some(""), Some("b"), Some("b")),
        ] {
            match attribute_closure(base, candidate, control, true) {
                ClosureAttribution::Unevaluated(reason) => {
                    assert_eq!(reason.code, "closure_evaluation_failed")
                }
                other => panic!("unexpected attribution: {other:?}"),
            }
        }
    }

    fn report_with(full: ProofResult, i2: ProofResult) -> CheckReport {
        let source = SourceSummary {
            revision: "rev".into(),
            source_path: "/repo".into(),
            digest: Some("digest".into()),
            pinned: true,
            dirty: false,
            tree: Some("tree".into()),
            untracked: UntrackedSummary {
                count: 0,
                included: false,
            },
        };
        let system = SystemCheckReport {
            system: crate::config_layer::SystemRef {
                surface_id: "nixos".into(),
                name: "device".into(),
                closure_attr: "nixosConfigurations.device.config.system.build.toplevel".into(),
            },
            status: CheckStatus::Proven,
            proof: ProofLevels {
                schema_syntax: ProofResult::Proven,
                structural: ProofResult::Proven,
                value_paired: ProofResult::Proven,
                isolation_target_path: i2.clone(),
                isolation_closure: ProofResult::not_evaluated("deferred_cfg4_closure_proof"),
                full_systems: full,
            },
            changes: Vec::new(),
            raw: None,
            attribution: None,
            derivation_diff: None,
            full_system: None,
        };
        CheckReport {
            schema_version: 1,
            status: CheckStatus::Proven,
            base: source.clone(),
            candidate: source,
            base_view: crate::config_layer::BaseViewSummary {
                available: true,
                used: true,
                reason: None,
            },
            environment: EvalEnvironment::default(),
            limits: EvalLimits::default(),
            coverage: crate::config_layer::CoverageSummary {
                surface_id: "nixos".into(),
                discovered_via: "nixosConfigurations".into(),
                hidden_systems: crate::config_layer::HiddenSystems::NotDiscovered,
                unsupported_surfaces: Vec::new(),
                limitations: Vec::new(),
            },
            proof: ProofLevels {
                schema_syntax: ProofResult::Proven,
                structural: ProofResult::Proven,
                value_paired: ProofResult::Proven,
                isolation_target_path: i2,
                isolation_closure: ProofResult::not_evaluated("deferred_cfg4_closure_proof"),
                full_systems: ProofResult::Proven,
            },
            systems: vec![system],
            drift: Vec::new(),
            brings: None,
        }
    }

    #[test]
    fn write_gate_is_monotone_and_requires_in_scope_full_systems() {
        let report = report_with(ProofResult::Proven, ProofResult::Proven);
        let scope = vec!["device".to_string()];
        let gate = write_gate(&report, &scope);
        assert!(gate.satisfied, "gate blocking: {:?}", gate.blocking);
        assert_eq!(gate.required.len(), 8);

        // Vacuous I2 is accepted.
        let vacuous = report_with(
            ProofResult::Proven,
            ProofResult::not_evaluated("no_out_of_scope_systems"),
        );
        assert!(write_gate(&vacuous, &scope).satisfied);

        // Failing in-scope level 4 blocks.
        let failed_full = report_with(
            ProofResult::Failed {
                failures: vec![ProofFailure {
                    code: "assertion_failed".into(),
                    detail: "failed".into(),
                    system: Some("device".into()),
                    path: None,
                }],
            },
            ProofResult::Proven,
        );
        let gate = write_gate(&failed_full, &scope);
        assert!(!gate.satisfied);
        assert!(gate
            .blocking
            .iter()
            .any(|failure| failure.code == "assertion_failed"));

        // Unprovable/not evaluated never satisfies.
        let unprovable = report_with(
            ProofResult::Unprovable {
                reason: ProofReason::new("closure_evaluation_failed"),
            },
            ProofResult::Proven,
        );
        assert!(!write_gate(&unprovable, &scope).satisfied);
        let not_evaluated = report_with(
            ProofResult::not_evaluated("level4_deferred"),
            ProofResult::Proven,
        );
        assert!(!write_gate(&not_evaluated, &scope).satisfied);

        // Missing in-scope system blocks.
        assert!(!write_gate(&report, &["missing".to_string()]).satisfied);
        // Out-of-scope system report failure does not block when in-scope is proven.
        let mut out_of_scope = report.clone();
        out_of_scope.systems.push(SystemCheckReport {
            system: crate::config_layer::SystemRef {
                surface_id: "nixos".into(),
                name: "other".into(),
                closure_attr: "other".into(),
            },
            status: CheckStatus::Unprovable,
            proof: ProofLevels {
                schema_syntax: ProofResult::Proven,
                structural: ProofResult::Proven,
                value_paired: ProofResult::Proven,
                isolation_target_path: ProofResult::Proven,
                isolation_closure: ProofResult::Unprovable {
                    reason: ProofReason::new("closure_evaluation_failed"),
                },
                full_systems: ProofResult::Unprovable {
                    reason: ProofReason::new("closure_evaluation_failed"),
                },
            },
            changes: Vec::new(),
            raw: None,
            attribution: None,
            derivation_diff: None,
            full_system: None,
        });
        out_of_scope.proof.isolation_closure = ProofResult::Unprovable {
            reason: ProofReason::new("closure_evaluation_failed"),
        };
        assert!(write_gate(&out_of_scope, &scope).satisfied);
    }

    #[test]
    fn digests_are_sensitive_and_stable() {
        let a = doc("set-a", &["x"], IntentOp::Set, Value::Bool(true));
        let b = doc("set-a", &["x"], IntentOp::Set, Value::Bool(false));
        let mut set_a = IntentSet::new();
        set_a.set_document(a.clone());
        let mut set_b = IntentSet::new();
        set_b.set_document(b);
        let digest_a = intent_set_digest(&set_a);
        assert_eq!(digest_a, intent_set_digest(&set_a));
        assert_ne!(digest_a, intent_set_digest(&set_b));
        assert_eq!(digest_a.len(), 64);

        let input = ProposalDigestInput {
            base_digest: "base".into(),
            lock_digest: "lock".into(),
            intent_set_digest: digest_a.clone(),
            loader_version: "1".into(),
            resolved_scope: BTreeMap::from([("device".to_string(), vec!["set-a".into()])]),
            environment_digest: "env".into(),
        };
        let digest = compute_proposal_digest(&input);
        assert_eq!(digest, ProposalDigest::compute(&input));
        assert_eq!(digest.as_str().len(), 64);
        let mut other = input.clone();
        other.resolved_scope.insert("other".into(), vec![]);
        assert_ne!(digest, compute_proposal_digest(&other));
        let mut other = input;
        other.loader_version = "2".into();
        assert_ne!(digest, compute_proposal_digest(&other));

        let _ = EvalEnvironment::default();
    }
    #[test]
    fn v1_fixture_canonical_bytes_unchanged() {
        let raw =
            include_str!("../../../tests/fixtures/config-intents/nod/intents/set-enable.json");
        let parsed = IntentDocument::from_json_str(raw).unwrap();
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(required_schema_version(&parsed), 1);
        let bytes = canonical_bytes(&parsed).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), raw);
        let other =
            include_str!("../../../tests/fixtures/intent-existing-repo/intents/set-optbool.json");
        let parsed = IntentDocument::from_json_str(other).unwrap();
        assert_eq!(
            String::from_utf8(canonical_bytes(&parsed).unwrap()).unwrap(),
            other
        );
    }

    #[test]
    fn v2_selector_and_exclusion_ids_are_stable() {
        let selector = Selector::tag("edge");
        let scope_a = IntentScope::with_selector(vec!["alpha".into()], selector.clone());
        let scope_b = IntentScope::with_selector(vec!["beta".into()], selector);
        let p = path(&["optBool"]);
        assert_eq!(
            derive_id_v2(IntentOp::Set, Some(&p), None, &scope_a),
            derive_id_v2(IntentOp::Set, Some(&p), None, &scope_b)
        );
        assert_ne!(
            derive_id_v2(IntentOp::Set, Some(&p), None, &scope_a),
            derive_id_v2(IntentOp::Set, Some(&p), None, &scope(&["alpha"]))
        );
        let module = ModuleRef {
            kind: ModuleKind::RepoPath,
            path: "modules/features/foo.nix".into(),
        };
        let scope = scope(&["beta", "alpha"]);
        let first = derive_id_v2(IntentOp::ExcludeModule, None, Some(&module), &scope);
        assert_eq!(
            first,
            derive_id_v2(IntentOp::ExcludeModule, None, Some(&module), &scope)
        );
        assert!(first
            .as_str()
            .starts_with("exclude-module-modules-features-"));
        assert!(!first.as_str().contains("-sums-"));
        let selector_scope =
            IntentScope::with_selector(vec!["alpha".into()], Selector::tag("edge"));
        let selector_id = derive_id_v2(
            IntentOp::ExcludeModule,
            None,
            Some(&module),
            &selector_scope,
        );
        let other_selector_scope =
            IntentScope::with_selector(vec!["beta".into()], Selector::tag("edge"));
        assert_eq!(
            selector_id,
            derive_id_v2(
                IntentOp::ExcludeModule,
                None,
                Some(&module),
                &other_selector_scope
            )
        );
        // v1 formula unchanged for non-selector documents.
        let v1 = derive_id(IntentOp::Set, &p, &scope);
        assert_eq!(v1, derive_id_v2(IntentOp::Set, Some(&p), None, &scope));
    }

    #[test]
    fn schema_v2_accepts_new_shapes_and_refuses_bad_ones() {
        let selector_doc = r#"{
            "schema_version": 2,
            "id": "set-selector",
            "surface": "nixos",
            "scope": {"systems": ["device"], "selector": {"tag": "edge"}},
            "path": ["optBool"],
            "op": "set",
            "value": {"kind": "literal", "data": true},
            "reason": "select",
            "actor": "user:test"
        }"#;
        let doc = IntentDocument::from_json_str(selector_doc).unwrap();
        assert_eq!(doc.schema_version, 2);
        assert_eq!(doc.scope.selector, Some(Selector::tag("edge")));
        let bytes = canonical_bytes(&doc).unwrap();
        assert_eq!(
            IntentDocument::from_json_str(std::str::from_utf8(&bytes).unwrap()).unwrap(),
            doc
        );
        assert_eq!(required_schema_version(&doc), 2);

        let exclude_doc = r#"{
            "schema_version": 2,
            "id": "exclude-x",
            "surface": "nixos",
            "scope": {"systems": ["device"]},
            "op": "exclude-module",
            "module": {"kind": "modules_path", "path": "services/x.nix"},
            "reason": "exclude",
            "actor": "user:test"
        }"#;
        let parsed = IntentDocument::from_json_str(exclude_doc).unwrap();
        assert_eq!(parsed.op, IntentOp::ExcludeModule);
        assert!(parsed.path.is_none() && parsed.value.is_none());
        assert_eq!(
            parsed.module.as_ref().unwrap().kind,
            ModuleKind::ModulesPath
        );

        let package_doc = r#"{
            "schema_version": 2,
            "id": "set-package",
            "surface": "nixos",
            "scope": {"systems": ["device"]},
            "path": ["optPkg"],
            "op": "set",
            "value": {"kind": "package", "data": {"attr": ["hello"]}},
            "reason": "package",
            "actor": "user:test"
        }"#;
        let parsed = IntentDocument::from_json_str(package_doc).unwrap();
        assert!(matches!(parsed.value, Some(IntentValue::Package(_))));
        assert_eq!(required_schema_version(&parsed), 2);

        let add_package_doc = package_doc
            .replace("\"op\": \"set\"", "\"op\": \"add\"")
            .replace(
                "\"data\": {\"attr\": [\"hello\"]}",
                "\"data\": [{\"attr\": [\"hello\"]}, {\"attr\": [\"bye\"]}]",
            );
        IntentDocument::from_json_str(&add_package_doc).unwrap();

        // v1 schema cannot carry v2 features.
        let v1_with_selector =
            selector_doc.replace("\"schema_version\": 2", "\"schema_version\": 1");
        assert_eq!(
            code(&IntentDocument::from_json_str(&v1_with_selector).unwrap_err()),
            "config.intent_invalid"
        );
        let v1_package = package_doc.replace("\"schema_version\": 2", "\"schema_version\": 1");
        assert!(IntentDocument::from_json_str(&v1_package).is_err());
        let exclude_with_path =
            exclude_doc.replace("\"module\":", "\"path\": [\"x\"], \"module\":");
        assert!(IntentDocument::from_json_str(&exclude_with_path).is_err());
        let bad_nod = exclude_doc.replace("services/x.nix", "nod/loader.nix");
        assert_eq!(
            code(
                &IntentDocument::from_json_str(
                    bad_nod
                        .replace("\"modules_path\"", "\"repo_path\"")
                        .as_str()
                )
                .unwrap_err()
            ),
            "config.reserved_path"
        );
        let unknown_package_op =
            package_doc.replace("\"attr\": [\"hello\"]", "\"attr\": [\"__bad\"]");
        assert!(IntentDocument::from_json_str(&unknown_package_op).is_err());
        let bad_selector =
            selector_doc.replace("\"tag\": \"edge\"", "\"all\": true, \"tag\": \"edge\"");
        assert!(IntentDocument::from_json_str(&bad_selector).is_err());
        let bad_freeze = package_doc.replace(
            "\"op\": \"set\"",
            "\"op\": \"override\", \"freeze\": {\"base_digest\": \"zz\"}",
        );
        assert!(IntentDocument::from_json_str(&bad_freeze).is_err());
    }

    #[test]
    fn snapshot_remove_truth_table_and_digest_stability() {
        let base = serde_json::json!(["a", "b", "a", "c"]);
        let removed = vec![Value::String("a".into()), Value::String("c".into())];
        let result = snapshot_remove(&base, &removed, Collection::List).unwrap();
        assert_eq!(result, serde_json::json!(["b"]));
        let missing =
            snapshot_remove(&base, &[Value::String("z".into())], Collection::List).unwrap_err();
        assert_eq!(code(&missing), "config.snapshot_element_absent");
        let attrs = serde_json::json!({"a": 1, "b": 2});
        let result =
            snapshot_remove(&attrs, &[Value::String("a".into())], Collection::Attrs).unwrap();
        assert_eq!(result, serde_json::json!({"b": 2}));
        let missing =
            snapshot_remove(&attrs, &[Value::String("z".into())], Collection::Attrs).unwrap_err();
        assert_eq!(code(&missing), "config.snapshot_element_absent");
        let wrong = snapshot_remove(&attrs, &[], Collection::List).unwrap_err();
        assert_eq!(code(&wrong), "config.snapshot_unrepresentable");
        let digest_a = base_digest(&serde_json::json!({"b": 1, "a": [1, true]}));
        let digest_b = base_digest(&serde_json::json!({"a": [1, true], "b": 1}));
        assert_eq!(digest_a, digest_b);
        assert_eq!(digest_a.len(), 64);
        assert_ne!(
            digest_a,
            base_digest(&serde_json::json!({"a": [1, false], "b": 1}))
        );
    }

    #[test]
    fn selector_package_and_exclusion_claims_validation() {
        for good in [
            Selector::all(),
            Selector::tag("edge"),
            Selector::role("server"),
            Selector::tag_and_role("edge", "server"),
        ] {
            validate_selector(&good).unwrap();
        }
        for bad in [
            Selector {
                all: true,
                tag: Some("x".into()),
                role: None,
            },
            Selector {
                all: false,
                tag: None,
                role: None,
            },
            Selector::tag("with space"),
            Selector::role(" bad "),
            Selector::role("x".repeat(129)),
        ] {
            assert!(validate_selector(&bad).is_err());
        }
        for good in [
            vec!["hello".to_string()],
            vec!["gnu".into(), "hello".into()],
            vec!["a_b".into(), "c'd".into(), "e+f".into(), "g-h".into()],
        ] {
            validate_package_attr(&good).unwrap();
        }
        for bad in [
            vec![],
            vec!["".into()],
            vec!["1abc".into()],
            vec!["__x".into()],
            vec!["a.b".into()],
            vec!["a".to_string(); 17],
        ] {
            assert!(validate_package_attr(&bad).is_err());
        }
        let mut set = IntentSet::new();
        let mut exclude = doc("exclude-a", &["x"], IntentOp::Set, Value::Bool(true));
        exclude.schema_version = 2;
        exclude.op = IntentOp::ExcludeModule;
        exclude.path = None;
        exclude.value = None;
        exclude.module = Some(ModuleRef {
            kind: ModuleKind::RepoPath,
            path: "a.nix".into(),
        });
        set.set_document(exclude.clone());
        check_claims(&set, &[]).unwrap();
        let mut other = exclude.clone();
        other.id = IntentId::parse("exclude-b").unwrap();
        set.set_document(other);
        assert_eq!(
            code(&check_claims(&set, &[]).unwrap_err()),
            "config.duplicate_claim"
        );
        set.documents.remove(&IntentId::parse("exclude-b").unwrap());
        let mut different_kind = exclude.clone();
        different_kind.id = IntentId::parse("exclude-c").unwrap();
        different_kind.module = Some(ModuleRef {
            kind: ModuleKind::ModulesPath,
            path: "a.nix".into(),
        });
        set.set_document(different_kind);
        check_claims(&set, &[]).unwrap();
    }

    #[test]
    fn drift_findings_and_gate_extras_are_monotone() {
        let mut selector_doc = doc("set-selector", &["opt"], IntentOp::Set, Value::Bool(true));
        selector_doc.schema_version = 2;
        selector_doc.scope =
            IntentScope::with_selector(vec!["alpha".into(), "beta".into()], Selector::tag("edge"));
        let mut snapshot_doc = doc(
            "override-snapshot",
            &["list"],
            IntentOp::Override,
            serde_json::json!(["a"]),
        );
        snapshot_doc.schema_version = 2;
        snapshot_doc.freeze = Some(Freeze {
            base_digest: base_digest(&serde_json::json!(["a", "b"])),
            removed: Some(vec![Value::String("b".into())]),
        });
        let mut set = IntentSet::new();
        set.set_document(selector_doc);
        set.set_document(snapshot_doc);
        let resolved = BTreeMap::from([(
            IntentId::parse("set-selector").unwrap(),
            vec!["alpha".into(), "gamma".into()],
        )]);
        let bases = BTreeMap::from([(
            (
                IntentId::parse("override-snapshot").unwrap(),
                "device".to_string(),
            ),
            serde_json::json!(["a", "c"]),
        )]);
        let findings = drift_findings(&set, &resolved, &bases);
        assert!(findings
            .iter()
            .any(|finding| finding.kind == "selector_drift"
                && finding.id.as_str() == "set-selector"
                && finding.added == vec![Value::String("gamma".into())]
                && finding.removed == vec![Value::String("beta".into())]));
        assert!(findings
            .iter()
            .any(|finding| finding.kind == "snapshot_stale"
                && finding.id.as_str() == "override-snapshot"
                && finding.added == vec![Value::String("c".into())]));
        let report = report_with(ProofResult::Proven, ProofResult::Proven);
        let scope = vec!["device".to_string()];
        let clean = write_gate_with_extras(&report, &scope, &GateExtras::default());
        assert!(clean.satisfied);
        let blocked = write_gate_with_extras(
            &report,
            &scope,
            &GateExtras {
                fallout_unconfirmed: true,
                selector_resolution_unstable: true,
                adopt_not_equivalent: false,
            },
        );
        assert!(!blocked.satisfied);
        assert!(blocked
            .blocking
            .iter()
            .any(|failure| failure.code == "fallout_unconfirmed"));
        assert!(blocked
            .blocking
            .iter()
            .any(|failure| failure.code == "selector_resolution_unstable"));
    }
    #[test]
    fn intent_set_delta_collects_ids_systems_and_paths() {
        let a = doc("set-a", &["x"], IntentOp::Set, Value::Bool(true));
        let mut b = doc("set-b", &["y"], IntentOp::Set, Value::Bool(false));
        b.scope = scope(&["other"]);
        let mut before = IntentSet::new();
        before.set_document(a.clone());
        let mut after = IntentSet::new();
        let mut a_changed = a.clone();
        a_changed.reason = "changed reason".to_string();
        after.set_document(a_changed);
        after.set_document(b);
        let delta = intent_set_delta(&before, &after);
        assert_eq!(
            delta.ids,
            vec![
                IntentId::parse("set-a").unwrap(),
                IntentId::parse("set-b").unwrap()
            ]
        );
        assert_eq!(
            delta.systems,
            vec!["device".to_string(), "other".to_string()]
        );
        assert_eq!(delta.paths, vec![path(&["x"]), path(&["y"])]);
        assert_eq!(
            intent_set_delta(&before, &before),
            IntentSetDelta {
                ids: Vec::new(),
                systems: Vec::new(),
                paths: Vec::new(),
            }
        );
        let removed = intent_set_delta(&before, &IntentSet::new());
        assert_eq!(removed.ids, vec![IntentId::parse("set-a").unwrap()]);
        assert_eq!(removed.systems, vec!["device".to_string()]);
        assert_eq!(removed.paths, vec![path(&["x"])]);
    }
}
