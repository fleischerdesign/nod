//! Human recognition aids: 6-character display codes and printable labels.
//! Both are labels only, never credentials or identity proofs.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::error::EnrollmentError;

/// Unambiguous uppercase alphabet (no `0`, `1`, `I`, `L`, `O`), 31 symbols.
pub const DISPLAY_CODE_ALPHABET: &[u8; 31] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
/// Display code length.
pub const DISPLAY_CODE_LEN: usize = 6;
/// Largest byte value used by unbiased rejection sampling (`31 * 8 = 248`).
const REJECTION_LIMIT: u8 = 248;

/// Validated 6-character display code from the unambiguous alphabet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayCode(String);

impl DisplayCode {
    /// Parses and validates a display code.
    pub fn parse(value: &str) -> Result<Self, EnrollmentError> {
        let parsed = Self(value.to_string());
        parsed.validate()?;
        Ok(parsed)
    }

    /// Generates a fresh code from caller-supplied random bytes with rejection
    /// sampling (`reject >= 248`).
    pub fn from_random(random: &mut impl FnMut() -> u8) -> Result<Self, EnrollmentError> {
        let mut code = String::with_capacity(DISPLAY_CODE_LEN);
        let mut attempts = 0usize;
        while code.len() < DISPLAY_CODE_LEN {
            attempts += 1;
            if attempts > 1024 {
                return Err(EnrollmentError::InvalidRequest);
            }
            let byte = random();
            if byte >= REJECTION_LIMIT {
                continue;
            }
            code.push(
                DISPLAY_CODE_ALPHABET[(byte % DISPLAY_CODE_ALPHABET.len() as u8) as usize] as char,
            );
        }
        Ok(Self(code))
    }

    /// Validates shape and alphabet.
    pub fn validate(&self) -> Result<(), EnrollmentError> {
        if self.0.len() != DISPLAY_CODE_LEN {
            return Err(EnrollmentError::InvalidRequest);
        }
        if !self
            .0
            .bytes()
            .all(|byte| DISPLAY_CODE_ALPHABET.contains(&byte))
        {
            return Err(EnrollmentError::InvalidRequest);
        }
        Ok(())
    }

    /// Code text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DisplayCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DisplayCode {
    type Err = EnrollmentError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for DisplayCode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DisplayCode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for DisplayCode {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "DisplayCode".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::DisplayCode").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[ABCDEFGHJKMNPQRSTUVWXYZ23456789]{6}$",
            "description": "Six-character human recognition code (label only, never a credential)."
        })
    }
}

/// Validated printable device display label (1..=64 characters, no controls).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayLabel(String);

impl DisplayLabel {
    /// Parses and validates a label.
    pub fn parse(value: &str) -> Result<Self, EnrollmentError> {
        let parsed = Self(value.to_string());
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validates length and printable content.
    pub fn validate(&self) -> Result<(), EnrollmentError> {
        let count = self.0.chars().count();
        if count == 0 || count > 64 || self.0.trim().is_empty() {
            return Err(EnrollmentError::InvalidRequest);
        }
        if self.0.chars().any(char::is_control) {
            return Err(EnrollmentError::InvalidRequest);
        }
        Ok(())
    }

    /// Label text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DisplayLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DisplayLabel {
    type Err = EnrollmentError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for DisplayLabel {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DisplayLabel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for DisplayLabel {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "DisplayLabel".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::DisplayLabel").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": 64,
            "description": "Printable device display label (1..=64 characters, no control characters)."
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_code_alphabet_length_and_rejection_sampling_are_unbiased() {
        assert_eq!(DISPLAY_CODE_ALPHABET.len(), 31);
        for rejected in 248..=255u8 {
            let mut calls = 0;
            let values = [rejected, 0, 1, 2, 3, 4, 5];
            let mut index = 0;
            let code = DisplayCode::from_random(&mut || {
                calls += 1;
                let value = values[index];
                index += 1;
                value
            })
            .unwrap();
            assert_eq!(code.as_str(), "ABCDEF");
            assert_eq!(calls, 7);
        }
        assert!(DisplayCode::parse("abcdef").is_err());
        assert!(DisplayCode::parse("ABC0EF").is_err());
        assert!(DisplayCode::parse("ABCDE").is_err());
        assert!(DisplayCode::parse("ABCDEFG").is_err());
        assert!(DisplayCode::parse("ABC1EF").is_err());
        assert_eq!(DisplayCode::parse("ABCDEF").unwrap().as_str(), "ABCDEF");
    }

    #[test]
    fn display_label_bounds_and_control_rejection() {
        let min = DisplayLabel::parse("x").unwrap();
        assert_eq!(min.as_str(), "x");
        assert!(DisplayLabel::parse("").is_err());
        assert!(DisplayLabel::parse("   ").is_err());
        assert!(DisplayLabel::parse(&"x".repeat(64)).is_ok());
        assert!(DisplayLabel::parse(&"x".repeat(65)).is_err());
        assert!(DisplayLabel::parse("bad\nlabel").is_err());
        assert!(DisplayLabel::parse("device one").is_ok());
    }
}
