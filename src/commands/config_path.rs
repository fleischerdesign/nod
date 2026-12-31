//! Presentation-layer dotted option-path parsing for `nod config`.

use crate::application::contract::ApiError;
use crate::domain::config_layer::OptionPath;
use crate::domain::errors::NodError;
use serde_json::json;

/// Parses a dotted CLI option path with optional JSON-quoted segments.
///
/// Splits only on unquoted dots; quoted segments use JSON string escapes.
/// Empty segments are rejected as `config.invalid_path`.
pub fn parse_option_path(input: &str) -> Result<OptionPath, ApiError> {
    let invalid = |detail: &str| {
        ApiError::from(NodError::config_layer(
            "config.invalid_path",
            format!("invalid option path `{input}`: {detail}"),
        ))
        .with_details(json!({ "option": input }))
    };
    let chars: Vec<char> = input.chars().collect();
    if chars.is_empty() {
        return Err(invalid("path must not be empty"));
    }
    let mut segments = Vec::new();
    let mut index = 0usize;
    loop {
        if index >= chars.len() {
            return Err(invalid("empty segment"));
        }
        if chars[index] == '.' {
            return Err(invalid("empty segment"));
        }
        let segment = if chars[index] == '"' {
            let start = index;
            index += 1;
            let mut escaped = false;
            let mut closed = false;
            while index < chars.len() {
                let character = chars[index];
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    closed = true;
                    index += 1;
                    break;
                }
                index += 1;
            }
            if !closed {
                return Err(invalid("unterminated quoted segment"));
            }
            let literal: String = chars[start..index].iter().collect();
            let decoded: String = serde_json::from_str(&literal)
                .map_err(|_| invalid("invalid quoted segment escape sequence"))?;
            if index < chars.len() && chars[index] != '.' {
                return Err(invalid("unexpected characters after a quoted segment"));
            }
            decoded
        } else {
            let start = index;
            while index < chars.len() && chars[index] != '.' {
                if chars[index] == '"' {
                    return Err(invalid("quote must start a segment"));
                }
                index += 1;
            }
            chars[start..index].iter().collect::<String>()
        };
        if segment.trim().is_empty() {
            return Err(invalid("empty segment"));
        }
        segments.push(segment);
        if index == chars.len() {
            break;
        }
        // Current character is '.'; a trailing dot is an empty segment.
        index += 1;
        if index == chars.len() {
            return Err(invalid("trailing dot would create an empty segment"));
        }
    }
    OptionPath::new(segments)
        .map_err(|error| ApiError::from(error).with_details(json!({ "option": input })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_dotted_path() {
        let path = parse_option_path("services.nginx.enable").unwrap();
        assert_eq!(path.segments(), &["services", "nginx", "enable"]);
    }

    #[test]
    fn parses_quoted_segments_with_dots_and_escapes() {
        let path = parse_option_path(r#"services."foo.bar"."quote\"inside""#).unwrap();
        assert_eq!(
            path.segments(),
            &[
                "services".to_string(),
                "foo.bar".to_string(),
                "quote\"inside".to_string()
            ]
        );
    }

    #[test]
    fn rejects_empty_and_malformed_paths() {
        for bad in ["", ".", "a.", "a..b", "a.\"\"", "\"unterminated", "a\"b"] {
            let error = parse_option_path(bad).unwrap_err();
            assert_eq!(error.body.code, "config.invalid_path", "bad path {bad:?}");
            assert_eq!(
                error.body.kind,
                crate::application::contract::ErrorKind::InvalidInput
            );
        }
    }
}
