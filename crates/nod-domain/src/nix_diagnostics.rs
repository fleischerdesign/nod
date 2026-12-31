//! Readable classification of raw Nix evaluation output (ADR-098).
//!
//! Pure string analysis: no subprocesses, files or Nix library. The classifier
//! extracts one setting path and a short readable message from assertion
//! failures and upstream missing/wrongly-typed-option errors while the caller
//! keeps the bounded raw detail.

/// Maximum raw Nix output kept in `raw_detail` (last 16 KiB).
pub const RAW_DETAIL_LIMIT: usize = 16 * 1024;
/// Maximum readable message length kept in bytes.
const MESSAGE_LIMIT: usize = 2048;

/// Readable diagnostic extracted from raw Nix output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixDiagnostic {
    /// Readable primary message (no leading `error:` noise).
    pub message: String,
    /// Normalized setting path (`nod....`) when one was found.
    pub setting: Option<String>,
}

/// Classifies raw Nix output into a readable message and setting path.
pub fn classify(raw: &str) -> NixDiagnostic {
    let text = strip_ansi(raw);
    if let Some((message, setting)) = classify_assertions(&text) {
        return NixDiagnostic {
            message: truncate_message(&message),
            setting: normalize_setting(&setting),
        };
    }
    if let Some((message, setting)) = classify_option_error(&text) {
        return NixDiagnostic {
            message: truncate_message(&message),
            setting: normalize_setting(&setting),
        };
    }
    if let Some((message, setting)) = classify_generic_line(&text) {
        return NixDiagnostic {
            message: truncate_message(&message),
            setting: normalize_setting(&setting),
        };
    }
    let fallback = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.strip_prefix("error:").map(str::trim).unwrap_or(line))
        .unwrap_or("Nix evaluation failed");
    NixDiagnostic {
        message: truncate_message(fallback),
        setting: None,
    }
}

/// Returns the last [`RAW_DETAIL_LIMIT`] bytes of `raw` on a UTF-8 boundary.
pub fn tail_detail(raw: &str) -> String {
    if raw.len() <= RAW_DETAIL_LIMIT {
        return raw.to_string();
    }
    let mut start = raw.len() - RAW_DETAIL_LIMIT;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    raw[start..].to_string()
}

fn strip_ansi(text: &str) -> String {
    if !text.contains('\u{1b}') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    out
}

fn classify_assertions(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.contains("Failed assertions:") {
            let tail = line
                .split_once("Failed assertions:")
                .map(|(_, rest)| rest)
                .unwrap_or("");
            let mut candidates = vec![tail.to_string()];
            candidates.extend(lines.by_ref().map(str::to_string));
            for candidate in candidates {
                let trimmed = candidate.trim();
                if trimmed.is_empty() || trimmed.starts_with("error:") && !trimmed.contains("nod.")
                {
                    continue;
                }
                let cleaned = trimmed
                    .strip_prefix('-')
                    .or_else(|| trimmed.strip_prefix('*'))
                    .map(str::trim)
                    .unwrap_or(trimmed);
                let cleaned = cleaned
                    .strip_prefix("error:")
                    .map(str::trim)
                    .unwrap_or(cleaned);
                if let Some(setting) = find_setting(cleaned) {
                    return Some((cleaned.to_string(), setting));
                }
                if !cleaned.is_empty() && cleaned != "Failed assertions:" {
                    return Some((cleaned.to_string(), String::new()));
                }
            }
        }
    }
    None
}

fn classify_option_error(text: &str) -> Option<(String, String)> {
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let is_option_error = lower.contains("option")
            || lower.contains("definition for option")
            || lower.contains("does not exist")
            || lower.contains("has no default")
            || lower.contains("is not of type")
            || lower.contains("cannot be found");
        if !is_option_error {
            continue;
        }
        if let Some(setting) = find_setting(trimmed) {
            let message = trimmed
                .strip_prefix("error:")
                .map(str::trim)
                .unwrap_or(trimmed);
            if !message.is_empty() {
                return Some((message.to_string(), setting));
            }
        }
    }
    None
}

fn classify_generic_line(text: &str) -> Option<(String, String)> {
    for line in text.lines() {
        let trimmed = line.trim();
        let candidate = trimmed
            .strip_prefix("error:")
            .map(str::trim)
            .unwrap_or(trimmed);
        if candidate.starts_with("nod.") || candidate.starts_with("options.nod.") {
            if let Some(setting) = find_setting(candidate) {
                return Some((candidate.to_string(), setting));
            }
        }
    }
    None
}

/// Finds the first setting-looking token (`nod.` or `options.nod.`).
fn find_setting(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for prefix in ["options.nod.", "nod."] {
        let mut search_from = 0;
        while let Some(offset) = line[search_from..].find(prefix) {
            let index = search_from + offset;
            let boundary_before = index == 0
                || !matches!(
                    bytes[index - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.'
                );
            if !boundary_before {
                search_from = index + prefix.len();
                continue;
            }
            let rest = &line[index..];
            let end = rest
                .char_indices()
                .find(|(_, ch)| {
                    !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '"'))
                })
                .map(|(idx, _)| idx)
                .unwrap_or(rest.len());
            let token = rest[..end].trim_end_matches('.');
            let token = token.strip_prefix("options.").unwrap_or(token);
            // A setting path needs at least `nod.<name>`.
            if token.len() > 4 && token.contains('.') {
                return Some(token.to_string());
            }
            search_from = index + prefix.len();
        }
    }
    None
}

fn normalize_setting(setting: &str) -> Option<String> {
    let setting = setting.trim().trim_end_matches('.');
    if setting == "nod" || setting.len() <= 4 {
        return None;
    }
    let normalized = setting.strip_prefix("options.").unwrap_or(setting);
    if normalized.starts_with("nod.") {
        Some(normalized.to_string())
    } else {
        None
    }
}

fn truncate_message(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.len() <= MESSAGE_LIMIT {
        return trimmed.to_string();
    }
    let mut end = MESSAGE_LIMIT;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_failed_assertion_with_setting() {
        let raw = "error: Failed assertions:\n- nod.deviceProfile.image.digest is required unless nod.deviceProfile.image.archive is set (pin a sha256 digest)\n";
        let diagnostic = classify(raw);
        assert_eq!(
            diagnostic.setting.as_deref(),
            Some("nod.deviceProfile.image.digest")
        );
        assert!(diagnostic
            .message
            .contains("nod.deviceProfile.image.digest"));
        assert!(!diagnostic.message.starts_with("error:"));
    }

    #[test]
    fn classifies_real_captured_nix_assertion_fixture() {
        let raw = include_str!("../../../tests/fixtures/nix-eval-assertion.txt");
        let diagnostic = classify(raw);
        assert_eq!(
            diagnostic.setting.as_deref(),
            Some("nod.deviceProfile.containers.app.health.http")
        );
        assert_eq!(
            diagnostic.message,
            "nod.deviceProfile.containers.app.health.http requires a published TCP port or network = \"host\" (set nod.deviceProfile.containers.app.health.http.port or publish a TCP host port)"
        );
        assert_eq!(tail_detail(raw), raw);
    }

    #[test]
    fn classifies_upstream_option_type_and_missing_errors() {
        let wrong_type = "error: A definition for option `nod.deviceProfile.containers.app.ports.[definition 1-entry 1].container' is not of type `port'.\n";
        let diagnostic = classify(wrong_type);
        assert_eq!(
            diagnostic.setting.as_deref(),
            Some("nod.deviceProfile.containers.app.ports")
        );
        assert!(diagnostic.message.contains("not of type"));

        let missing =
            "error: The option `options.nod.node.unknown' does not exist. Definition values:\n";
        let diagnostic = classify(missing);
        assert_eq!(diagnostic.setting.as_deref(), Some("nod.node.unknown"));
        assert!(diagnostic.message.contains("does not exist"));
    }

    #[test]
    fn classifies_generic_nod_message_and_falls_back() {
        let diagnostic =
            classify("trace: something\nerror: nod.healthChecks.settleSecs must be non-negative\n");
        assert_eq!(
            diagnostic.setting.as_deref(),
            Some("nod.healthChecks.settleSecs")
        );
        assert_eq!(
            diagnostic.message,
            "nod.healthChecks.settleSecs must be non-negative"
        );

        let plain = classify("error: cannot coerce a set to a string\n");
        assert_eq!(plain.setting, None);
        assert_eq!(plain.message, "cannot coerce a set to a string");
    }

    #[test]
    fn tail_detail_keeps_last_16_kib_on_a_utf8_boundary() {
        let short = "small";
        assert_eq!(tail_detail(short), "small");
        let raw = format!("{}é-tail", "x".repeat(RAW_DETAIL_LIMIT + 10));
        let tail = tail_detail(&raw);
        assert!(tail.len() <= RAW_DETAIL_LIMIT);
        assert!(tail.ends_with("é-tail"));
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
    }
}
