//! Environment-file parsing for integration credentials (ADR-088).
//!
//! A provider adapter receives only the variables an integration declares in
//! `env`. Values may come from files listed in `env_files`, so secrets do not
//! need to live in the daemon's own environment. Parsing is pure and lives in
//! the domain; reading files belongs to the infrastructure adapter.

use std::collections::BTreeMap;

use crate::errors::NodError;

/// Parses `KEY=VALUE` lines, comments and quoted values.
///
/// - Blank lines and lines whose first non-whitespace character is `#` or `;`
///   are ignored.
/// - An optional `export ` prefix is accepted.
/// - Values may be unquoted (trimmed, with a whitespace-preceded `#` starting
///   an inline comment), single-quoted (literal), or double-quoted (with
///   `\\`, `\"`, `\n`, `\r` and `\t` escapes).
/// - Later duplicate keys override earlier ones.
/// - Error messages name the line or key, never a value.
pub fn parse_env_file(text: &str) -> Result<BTreeMap<String, String>, NodError> {
    let mut values = BTreeMap::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let (key_part, value_part) = trimmed.split_once('=').ok_or_else(|| {
            NodError::config(format!(
                "environment file line {line_number}: expected KEY=VALUE"
            ))
        })?;
        let key = key_part
            .trim()
            .strip_prefix("export ")
            .unwrap_or(key_part.trim())
            .trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
            || key
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_digit())
        {
            return Err(NodError::config(format!(
                "environment file line {line_number}: invalid variable name `{key}`"
            )));
        }
        let value = parse_value(value_part.trim(), line_number)?;
        values.insert(key.to_string(), value);
    }
    Ok(values)
}

fn parse_value(raw: &str, line_number: usize) -> Result<String, NodError> {
    if let Some(rest) = raw.strip_prefix('\'') {
        let Some(end) = rest.find('\'') else {
            return Err(NodError::config(format!(
                "environment file line {line_number}: unterminated single quote"
            )));
        };
        let trailing = rest[end + 1..].trim();
        if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
            return Err(NodError::config(format!(
                "environment file line {line_number}: unexpected characters after closing quote"
            )));
        }
        return Ok(rest[..end].to_string());
    }
    if let Some(rest) = raw.strip_prefix('"') {
        let mut value = String::new();
        let mut characters = rest.chars().peekable();
        let mut closed = false;
        while let Some(character) = characters.next() {
            match character {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => {
                    let Some(escaped) = characters.next() else {
                        return Err(NodError::config(format!(
                            "environment file line {line_number}: unterminated escape"
                        )));
                    };
                    match escaped {
                        'n' => value.push('\n'),
                        'r' => value.push('\r'),
                        't' => value.push('\t'),
                        '\\' => value.push('\\'),
                        '"' => value.push('"'),
                        other => {
                            value.push('\\');
                            value.push(other);
                        }
                    }
                }
                other => value.push(other),
            }
        }
        if !closed {
            return Err(NodError::config(format!(
                "environment file line {line_number}: unterminated double quote"
            )));
        }
        let trailing: String = characters.collect();
        let trailing = trailing.trim();
        if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
            return Err(NodError::config(format!(
                "environment file line {line_number}: unexpected characters after closing quote"
            )));
        }
        return Ok(value);
    }

    // Unquoted: strip an inline comment only when `#` follows whitespace.
    let mut end = raw.len();
    for (index, character) in raw.char_indices() {
        if character == '#'
            && (index == 0
                || raw[..index]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace))
        {
            end = index;
            break;
        }
    }
    Ok(raw[..end].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comments_quotes_and_exports() {
        let parsed = parse_env_file(
            r#"
# comment
; another comment
TOKEN=plain value
export API_KEY=abc123
INLINE=value # trailing comment
HASHES=abc#def
SINGLE='hello # world'
DOUBLE="line1\nline2 \"quoted\" \\ end"
EMPTY=
"#,
        )
        .unwrap();
        assert_eq!(parsed["TOKEN"], "plain value");
        assert_eq!(parsed["API_KEY"], "abc123");
        assert_eq!(parsed["INLINE"], "value");
        assert_eq!(parsed["HASHES"], "abc#def");
        assert_eq!(parsed["SINGLE"], "hello # world");
        assert_eq!(parsed["DOUBLE"], "line1\nline2 \"quoted\" \\ end");
        assert_eq!(parsed["EMPTY"], "");
    }

    #[test]
    fn later_duplicates_override_earlier_ones() {
        let parsed = parse_env_file("TOKEN=one\nTOKEN=two\n").unwrap();
        assert_eq!(parsed["TOKEN"], "two");
    }

    #[test]
    fn malformed_lines_fail_without_echoing_values() {
        for bad in [
            "NO_EQUALS\n",
            "1BAD=secret\n",
            "BAD NAME=secret\n",
            "QUOTE='unterminated secret\n",
            "DOUBLE=\"unterminated secret\n",
            "TRAIL='value' secret\n",
        ] {
            let error = parse_env_file(bad).unwrap_err();
            assert!(!error.to_string().contains("secret"), "{error}");
        }
    }
}
