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
    /// Agent identity when the request was authenticated with an agent token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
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
            agent: None,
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
        if let Some(agent) = pattern.strip_prefix("agent:") {
            return agent == "*" || crate::domain::agent::is_valid_agent_name(agent);
        }
        false
    }

    /// Whether this actor matches one policy pattern.
    ///
    /// Supported forms: `*`, `user:<name>`, `uid:<n>`, `group:<name>`,
    /// `agent:<name>` and `agent:*`.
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
        if let Some(pattern) = pattern.strip_prefix("agent:") {
            return match self.agent.as_deref() {
                Some(_) if pattern == "*" => true,
                Some(agent) => agent == pattern,
                None => false,
            };
        }
        false
    }

    /// Whether `patterns` contains a match for this actor.
    pub fn matches_any(&self, patterns: &[String]) -> bool {
        patterns.iter().any(|pattern| self.matches(pattern))
    }

    /// Whether two actors denote the same identity.
    ///
    /// Identity is the OS uid/login (either matching) combined with the agent:
    /// a human and an agent on the same OS user are the same identity, while
    /// two distinct agent identities on the same OS user are distinct.
    pub fn same_identity(&self, other: &Actor) -> bool {
        let same_os = self.uid == other.uid || self.user == other.user;
        let same_agent = self.agent.is_none() || other.agent.is_none() || self.agent == other.agent;
        same_os && same_agent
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
            agent: None,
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
            "agent:",
            "agent:Bad Name",
            "sudo:yes",
        ] {
            assert!(!actor.matches(pattern), "pattern={pattern}");
            assert!(!Actor::is_valid_pattern(pattern), "pattern={pattern}");
        }
    }

    #[test]
    fn agent_patterns_match_and_validate() {
        let agent = Actor {
            agent: Some("ci-worker".into()),
            ..alice()
        };
        assert!(agent.matches("agent:ci-worker"));
        assert!(agent.matches("agent:*"));
        assert!(!agent.matches("agent:other"));
        assert!(!alice().matches("agent:*"));
        assert!(Actor::is_valid_pattern("agent:ci-worker"));
        assert!(Actor::is_valid_pattern("agent:*"));
        assert!(Actor::is_valid_pattern("agent:a.b_c-1"));
        assert!(!Actor::is_valid_pattern("agent:"));
        assert!(!Actor::is_valid_pattern("agent:-bad"));
        assert!(!Actor::is_valid_pattern("agent:UPPER"));
        assert!(!Actor::is_valid_pattern("agent:bad name"));
    }

    #[test]
    fn identity_comparison_uses_uid_or_name_and_agent_identity() {
        let actor = alice();
        assert!(actor.same_identity(&Actor {
            uid: 1000,
            user: "other".into(),
            groups: vec![],
            agent: None,
        }));
        assert!(actor.same_identity(&Actor {
            uid: 42,
            user: "alice".into(),
            groups: vec![],
            agent: None,
        }));
        assert!(!actor.same_identity(&Actor {
            uid: 42,
            user: "bob".into(),
            groups: vec![],
            agent: None,
        }));

        let agent_a = Actor {
            agent: Some("agent-a".into()),
            ..actor.clone()
        };
        let agent_b = Actor {
            agent: Some("agent-b".into()),
            ..actor.clone()
        };
        assert!(actor.same_identity(&agent_a));
        assert!(agent_a.same_identity(&actor));
        assert!(agent_a.same_identity(&agent_a));
        assert!(!agent_a.same_identity(&agent_b));
        assert!(!agent_b.same_identity(&agent_a));
    }

    #[test]
    fn actor_round_trips_through_json() {
        let actor = alice();
        let json = serde_json::to_string(&actor).unwrap();
        let back: Actor = serde_json::from_str(&json).unwrap();
        assert_eq!(actor, back);
    }
}
