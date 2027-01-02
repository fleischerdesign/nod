//! Pure Policy v2 option-path patterns and config-subject constants (CFG-5a).
//!
//! Patterns use the same dotted quoting as [`OptionPath::display_dotted`], so
//! output from `nod config explain` pastes into a policy rule unchanged.
//! Unquoted segments may contain `*` (matched with the small policy glob
//! semantics where only `*` is a wildcard); JSON-quoted segments are literal.
//! `**` is rejected; `?` must be JSON-quoted to be literal.

use crate::config_layer::OptionPath;
use crate::errors::NodError;
use crate::policy::glob_match;

/// Maximum bytes of one option-path pattern.
pub const MAX_OPTION_PATH_PATTERN_BYTES: usize = 256;
/// Maximum segments of one option-path pattern.
pub const MAX_OPTION_PATH_PATTERN_SEGMENTS: usize = 32;
/// Maximum patterns in one rule's `option_paths` or `surfaces` list.
pub const MAX_POLICY_PATTERNS_PER_RULE: usize = 64;
/// Maximum bytes of one surface id/glob.
pub const MAX_SURFACE_PATTERN_BYTES: usize = 64;
/// Maximum option paths in one policy config subject.
pub const MAX_CONFIG_POLICY_PATHS: usize = 1024;
/// Maximum systems in one policy config subject.
pub const MAX_CONFIG_POLICY_SYSTEMS: usize = 256;

/// Capabilities that carry a configuration policy subject (CFG-5a, plus
/// `deploy_apply` apply-side in CFG-5b-1).
pub const CONFIG_SUBJECT_CAPABILITIES: [&str; 5] = [
    "config_propose",
    "config_commit",
    "config_handover",
    "config_freeze",
    "deploy_apply",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatternSegment {
    text: String,
    literal: bool,
}

impl PatternSegment {
    fn matches(&self, segment: &str) -> bool {
        if self.literal || !self.text.contains('*') {
            self.text == segment
        } else {
            glob_match(&self.text, segment)
        }
    }

    fn is_glob(&self) -> bool {
        !self.literal && self.text.contains('*')
    }
}

/// Parsed Policy v2 option-path pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionPathPattern {
    raw: String,
    segments: Vec<PatternSegment>,
}

impl OptionPathPattern {
    /// Parses a dotted pattern with `display_dotted` quoting.
    pub fn parse(raw: &str) -> Result<Self, NodError> {
        let error = |reason: String| {
            NodError::config(format!("invalid option path pattern `{raw}`: {reason}"))
        };
        if raw.is_empty() {
            return Err(error("pattern must not be empty".to_string()));
        }
        if raw.len() > MAX_OPTION_PATH_PATTERN_BYTES {
            return Err(error(format!(
                "pattern exceeds {MAX_OPTION_PATH_PATTERN_BYTES} bytes"
            )));
        }
        let mut segments: Vec<PatternSegment> = Vec::new();
        let mut rest = raw;
        loop {
            if rest.is_empty() {
                return Err(error("pattern has an empty segment".to_string()));
            }
            if rest.starts_with('.') {
                return Err(error("pattern has an empty segment".to_string()));
            }
            if rest.starts_with('"') {
                let mut end = None;
                let mut escaped = false;
                for (index, character) in rest.char_indices() {
                    if index == 0 {
                        continue;
                    }
                    if escaped {
                        escaped = false;
                        continue;
                    }
                    match character {
                        '\\' => escaped = true,
                        '"' => {
                            end = Some(index + 1);
                            break;
                        }
                        '\n' | '\r' => {
                            return Err(error(
                                "quoted segment must be a single-line JSON string".to_string(),
                            ))
                        }
                        _ => {}
                    }
                }
                let Some(end) = end else {
                    return Err(error("unterminated quoted segment".to_string()));
                };
                let token = &rest[..end];
                let value: String = serde_json::from_str(token).map_err(|json_error| {
                    error(format!("invalid JSON-quoted segment: {json_error}"))
                })?;
                if value.trim().is_empty() {
                    return Err(error(
                        "option path segments must not be empty or whitespace-only".to_string(),
                    ));
                }
                segments.push(PatternSegment {
                    text: value,
                    literal: true,
                });
                let after = &rest[end..];
                if after.is_empty() {
                    break;
                }
                let Some(next) = after.strip_prefix('.') else {
                    return Err(error(
                        "quoted segment must be followed by `.` or the end".to_string(),
                    ));
                };
                if next.is_empty() {
                    return Err(error("pattern has an empty segment".to_string()));
                }
                rest = next;
            } else {
                let end = rest.find('.').unwrap_or(rest.len());
                let segment = &rest[..end];
                if segment.is_empty() {
                    return Err(error("pattern has an empty segment".to_string()));
                }
                if segment.contains('"') {
                    return Err(error("a quoted segment must start with `\"`".to_string()));
                }
                if segment.contains("**") {
                    return Err(error(
                        "`**` is not allowed in a pattern segment".to_string(),
                    ));
                }
                if segment.chars().any(|character| {
                    !(character.is_ascii_alphanumeric()
                        || matches!(character, '_' | '-' | '\'' | '@' | '*'))
                }) {
                    return Err(error(
                        "unquoted segments may contain only ASCII letters, digits, `_`, `-`, `'`, `@` or `*`; quote other segments"
                            .to_string(),
                    ));
                }
                segments.push(PatternSegment {
                    text: segment.to_string(),
                    literal: false,
                });
                if end == rest.len() {
                    break;
                }
                rest = &rest[end + 1..];
                if rest.is_empty() {
                    return Err(error("pattern has an empty segment".to_string()));
                }
            }
            if segments.len() > MAX_OPTION_PATH_PATTERN_SEGMENTS {
                return Err(error(format!(
                    "pattern exceeds {MAX_OPTION_PATH_PATTERN_SEGMENTS} segments"
                )));
            }
        }
        if segments.is_empty() {
            return Err(error("pattern must have at least one segment".to_string()));
        }
        if segments.len() > MAX_OPTION_PATH_PATTERN_SEGMENTS {
            return Err(error(format!(
                "pattern exceeds {MAX_OPTION_PATH_PATTERN_SEGMENTS} segments"
            )));
        }
        Ok(Self {
            raw: raw.to_string(),
            segments,
        })
    }

    /// Original pattern text.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Whether the pattern contains a wildcard segment.
    pub fn is_glob(&self) -> bool {
        self.segments.iter().any(PatternSegment::is_glob)
    }

    /// The exact option path when the pattern contains no wildcard.
    pub fn literal_path(&self) -> Option<OptionPath> {
        if self.is_glob() {
            return None;
        }
        Some(OptionPath::from_validated(
            self.segments
                .iter()
                .map(|segment| segment.text.clone())
                .collect(),
        ))
    }

    /// Whether `path` lies within this pattern: the pattern is a
    /// segment-wise prefix of the path.
    pub fn within(&self, path: &OptionPath) -> bool {
        let path_segments = path.segments();
        if path_segments.len() < self.segments.len() {
            return false;
        }
        self.segments
            .iter()
            .zip(path_segments.iter())
            .all(|(pattern, segment)| pattern.matches(segment))
    }

    /// Whether this pattern and `path` overlap: either one is a segment-wise
    /// prefix of the other.
    pub fn overlaps(&self, path: &OptionPath) -> bool {
        let path_segments = path.segments();
        let common = self.segments.len().min(path_segments.len());
        self.segments
            .iter()
            .take(common)
            .zip(path_segments.iter().take(common))
            .all(|(pattern, segment)| pattern.matches(segment))
    }
}

impl std::fmt::Display for OptionPathPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(segments: &[&str]) -> OptionPath {
        OptionPath::from_validated(segments.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn parses_display_dotted_paths_and_matches_exactly() {
        let samples = [
            vec!["boot", "loader", "enable"],
            vec!["services", "nginx", "virtualHosts", "example.com"],
            vec!["services", "nginx", "locations", "/api"],
            vec!["environment", "etc", "it's @ home"],
            vec!["weird", "segment with \"quotes\" and *"],
            vec!["a?b", "c*d"],
        ];
        for segments in samples {
            let option = path(&segments);
            let rendered = option.display_dotted();
            let pattern = OptionPathPattern::parse(&rendered).unwrap();
            assert_eq!(pattern.literal_path(), Some(option.clone()), "{rendered}");
            assert!(pattern.within(&option), "{rendered}");
            assert!(pattern.overlaps(&option), "{rendered}");
            assert!(!pattern.is_glob(), "{rendered}");
            assert_eq!(pattern.as_str(), rendered);
        }
    }

    #[test]
    fn quoted_segments_are_literal_and_wildcards_are_rejected() {
        let quoted = OptionPathPattern::parse("\"*\"").unwrap();
        assert!(!quoted.is_glob());
        assert_eq!(quoted.literal_path(), Some(path(&["*"])));
        assert!(quoted.within(&path(&["*"])));
        assert!(!quoted.within(&path(&["x"])));

        let quoted_star = OptionPathPattern::parse("services.\"nginx*\"").unwrap();
        assert!(quoted_star.within(&path(&["services", "nginx*"])));
        assert!(!quoted_star.within(&path(&["services", "nginx"])));

        let quoted_question = OptionPathPattern::parse("services.\"nginx?\"").unwrap();
        assert!(quoted_question.within(&path(&["services", "nginx?"])));
        assert!(!quoted_question.within(&path(&["services", "nginx"])));
    }

    #[test]
    fn unquoted_question_and_double_star_are_rejected() {
        assert!(OptionPathPattern::parse("services.nginx?").is_err());
        assert!(OptionPathPattern::parse("services.**").is_err());
        assert!(OptionPathPattern::parse("services.a**b").is_err());
        assert!(OptionPathPattern::parse("**").is_err());
    }

    #[test]
    fn rejects_empty_malformed_and_oversized_patterns() {
        for raw in [
            "",
            ".",
            "..",
            "services.",
            ".services",
            "services..nginx",
            "services.\"unterminated",
            "\"\"",
            "\"   \"",
            "services.\"a\"b",
            "services.ngi?nx",
        ] {
            assert!(OptionPathPattern::parse(raw).is_err(), "pattern={raw}");
        }
        let too_long = format!("a{}", "b".repeat(MAX_OPTION_PATH_PATTERN_BYTES));
        assert!(OptionPathPattern::parse(&too_long).is_err());
        let too_deep = (0..=MAX_OPTION_PATH_PATTERN_SEGMENTS)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(".");
        assert!(OptionPathPattern::parse(&too_deep).is_err());
    }

    #[test]
    fn within_and_overlaps_tables() {
        let nginx = path(&["services", "nginx"]);
        assert!(OptionPathPattern::parse("services.nginx")
            .unwrap()
            .within(&nginx));
        assert!(OptionPathPattern::parse("services.*")
            .unwrap()
            .within(&nginx));
        assert!(OptionPathPattern::parse("services.nginx")
            .unwrap()
            .within(&path(&["services", "nginx", "enable"])));
        assert!(!OptionPathPattern::parse("services.nginx")
            .unwrap()
            .within(&path(&["services", "nginx2"])));
        assert!(!OptionPathPattern::parse("services.nginx.enable")
            .unwrap()
            .within(&nginx));

        assert!(OptionPathPattern::parse("services.nginx")
            .unwrap()
            .overlaps(&path(&["services", "nginx", "enable"])));
        assert!(OptionPathPattern::parse("services.nginx.enable")
            .unwrap()
            .overlaps(&nginx));
        assert!(OptionPathPattern::parse("services.*")
            .unwrap()
            .overlaps(&path(&["services", "nginx", "enable"])));
        assert!(OptionPathPattern::parse("services.nginx.*")
            .unwrap()
            .overlaps(&nginx));
        assert!(!OptionPathPattern::parse("services.nginx")
            .unwrap()
            .overlaps(&path(&["services", "postgres"])));
        assert!(!OptionPathPattern::parse("boot.kernel")
            .unwrap()
            .overlaps(&nginx));
    }
}
