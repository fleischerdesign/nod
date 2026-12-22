//! Actor identity for policy evaluation, approvals and audit (P1).
//!
//! Resolution of the current process or a control-socket peer lives in
//! infrastructure; this module is the pure value object and pattern matcher.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One authenticated operator or service identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Actor {
    /// Effective numeric user id.
    pub uid: u32,
    /// Login name.
    pub user: String,
    /// Supplementary and primary group names.
    #[serde(default)]
    pub groups: Vec<String>,
}

impl Actor {
    /// Placeholder actor used only when no identity was bound in a dependency
    /// free context. It never matches a concrete `user:`/`uid:`/`group:`
    /// pattern, only `*`.
    pub fn unknown() -> Self {
        Self {
            uid: u32::MAX,
            user: "unknown".to_string(),
            groups: Vec::new(),
        }
    }

    /// Whether a policy pattern is syntactically valid.
    pub fn is_valid_pattern(pattern: &str) -> bool {
        let pattern = pattern.trim();
        if pattern == "*" {
            return true;
        }
        if let Some(name) = pattern.strip_prefix("user:") {
            return !name.is_empty();
        }
        if let Some(uid) = pattern.strip_prefix("uid:") {
            return uid.parse::<u32>().is_ok();
        }
        if let Some(group) = pattern.strip_prefix("group:") {
            return !group.is_empty();
        }
        false
    }

    /// Whether this actor matches one policy pattern.
    ///
    /// Supported forms: `*`, `user:<name>`, `uid:<n>`, `group:<name>`.
    pub fn matches(&self, pattern: &str) -> bool {
        let pattern = pattern.trim();
        if pattern == "*" {
            return true;
        }
        if let Some(name) = pattern.strip_prefix("user:") {
            return self.user == name;
        }
        if let Some(uid) = pattern.strip_prefix("uid:") {
            return uid.parse::<u32>().is_ok_and(|wanted| wanted == self.uid);
        }
        if let Some(group) = pattern.strip_prefix("group:") {
            return self.groups.iter().any(|candidate| candidate == group);
        }
        false
    }

    /// Whether `patterns` contains a match for this actor.
    pub fn matches_any(&self, patterns: &[String]) -> bool {
        patterns.iter().any(|pattern| self.matches(pattern))
    }

    /// Whether two actors denote the same identity (uid or login name).
    pub fn same_identity(&self, other: &Actor) -> bool {
        self.uid == other.uid || self.user == other.user
    }
}

impl Default for Actor {
    fn default() -> Self {
        Self::unknown()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alice() -> Actor {
        Actor {
            uid: 1000,
            user: "alice".to_string(),
            groups: vec!["wheel".to_string(), "ops".to_string()],
        }
    }

    #[test]
    fn wildcard_matches_every_actor() {
        assert!(alice().matches("*"));
    }

    #[test]
    fn user_uid_and_group_patterns_match_the_right_dimension() {
        let actor = alice();
        assert!(actor.matches("user:alice"));
        assert!(!actor.matches("user:bob"));
        assert!(actor.matches("uid:1000"));
        assert!(!actor.matches("uid:0"));
        assert!(actor.matches("group:ops"));
        assert!(!actor.matches("group:root"));
    }

    #[test]
    fn malformed_or_unknown_patterns_never_match() {
        let actor = alice();
        for pattern in [
            "",
            "alice",
            "uid:not-a-number",
            "user:",
            "group:",
            "sudo:yes",
        ] {
            assert!(!actor.matches(pattern), "pattern={pattern}");
        }
    }

    #[test]
    fn identity_comparison_uses_uid_or_name() {
        let actor = alice();
        assert!(actor.same_identity(&Actor {
            uid: 1000,
            user: "other".into(),
            groups: vec![],
        }));
        assert!(actor.same_identity(&Actor {
            uid: 42,
            user: "alice".into(),
            groups: vec![],
        }));
        assert!(!actor.same_identity(&Actor {
            uid: 42,
            user: "bob".into(),
            groups: vec![],
        }));
    }

    #[test]
    fn actor_round_trips_through_json() {
        let actor = alice();
        let json = serde_json::to_string(&actor).unwrap();
        let back: Actor = serde_json::from_str(&json).unwrap();
        assert_eq!(actor, back);
    }
}
