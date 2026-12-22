//! CLI surface policy classification (H5).
//!
//! Every CLI command and subcommand is classified here. Commands already
//! authorized by a catalog operation, sync/provider use case, daemon control
//! method or MCP tool policy are mapped explicitly and not evaluated a second
//! time. CLI-only utilities are authorized with a host-agnostic capability
//! (`cli_*`) through the same `evaluate_policy` engine as everything else;
//! mutating CLI-only commands are audited through the daemon audit store when
//! it is active.

use crate::application::catalog::Effect;
use crate::application::contract::ApiError;
use crate::application::governance::{evaluate_policy, PolicyFailure};
use crate::commands::wiring::Governance;
use crate::config::options::{
    CacheCommands, Commands, DaemonCommands, ProviderCommands, SecretCommands, StoreCommands,
    SyncCommand,
};
use crate::domain::audit::{AuditEntry, AuditOperation};
use crate::domain::time::now;

/// One CLI-only capability classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CliCapabilitySpec {
    /// Stable policy capability id (`cli_*`).
    pub id: &'static str,
    /// Effect class for authorization, audit and documentation.
    pub effect: Effect,
}

impl CliCapabilitySpec {
    const fn new(id: &'static str, effect: Effect) -> Self {
        Self { id, effect }
    }

    /// Whether the command may change local or remote state.
    pub fn is_mutating(self) -> bool {
        self.effect != Effect::ReadOnly
    }
}

/// How one CLI leaf command is covered by policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliPolicyClass {
    /// Already authorized deeper in the stack; do not evaluate again.
    AlreadyEnforced {
        /// Capability or control method that performs the check.
        capability: &'static str,
        /// Layer that enforces it.
        mechanism: &'static str,
    },
    /// Authorized here with a CLI-only capability.
    Cli(CliCapabilitySpec),
}

/// Classifies one CLI command/subcommand. The match is exhaustive so a new
/// command cannot be added without classifying it.
pub fn classify_command(command: &Commands) -> CliPolicyClass {
    match command {
        Commands::Switch { .. } | Commands::Test { .. } | Commands::Boot { .. } => {
            already("deploy_apply", "catalog_operation")
        }
        Commands::Build { .. } => cli("cli_build", Effect::StateChanging),
        Commands::Check { .. } => cli("cli_check", Effect::ReadOnly),
        Commands::Mcp { .. } => already("mcp", "mcp_tool_policy"),
        Commands::Capabilities => already("capabilities_list", "catalog_operation"),
        Commands::Approve { .. } => already("approval.create", "daemon_control"),
        Commands::Approvals { .. } => already("approval.list", "daemon_control"),
        Commands::Agent { command } => match command {
            crate::config::options::AgentCommands::Add { .. } => {
                already("agent.add", "daemon_control")
            }
            crate::config::options::AgentCommands::List { .. } => {
                already("agent.list", "daemon_control")
            }
            crate::config::options::AgentCommands::Revoke { .. } => {
                already("agent.revoke", "daemon_control")
            }
            crate::config::options::AgentCommands::Rotate { .. } => {
                already("agent.rotate", "daemon_control")
            }
        },
        Commands::Status { .. } => already("fleet_status", "catalog_operation"),
        Commands::Diff { .. } => already("fleet_diff", "catalog_operation"),
        Commands::Plan { .. } => already("fleet_plan", "catalog_operation"),
        Commands::Rollback { .. } => already("rollback_apply", "catalog_operation"),
        Commands::Drift { .. } => already("fleet_drift", "catalog_operation"),
        Commands::Audit { verify: true, .. } => already("audit.verify", "daemon_control"),
        Commands::Audit { verify: false, .. } => already("audit_list", "catalog_operation"),
        Commands::Ssh { .. } => cli("cli_ssh", Effect::Destructive),
        Commands::Exec { .. } => cli("cli_exec", Effect::Destructive),
        Commands::Dashboard { .. } => cli("cli_dashboard", Effect::ReadOnly),
        Commands::Inputs { .. } => cli("cli_inputs", Effect::ReadOnly),
        Commands::Metadata { .. } => cli("cli_metadata", Effect::ReadOnly),
        Commands::Update { .. } => cli("cli_update", Effect::StateChanging),
        Commands::Generations { .. } => cli("cli_generations", Effect::ReadOnly),
        Commands::Gc { dry_run, .. } => cli(
            "cli_gc",
            if *dry_run {
                Effect::ReadOnly
            } else {
                Effect::Destructive
            },
        ),
        Commands::Copy { .. } => cli("cli_copy", Effect::StateChanging),
        Commands::Eval { .. } => cli("cli_eval", Effect::ReadOnly),
        Commands::Repl { .. } => cli("cli_repl", Effect::ReadOnly),
        Commands::Info { .. } => cli("cli_info", Effect::ReadOnly),
        Commands::Reboot { .. } => cli("cli_reboot", Effect::Destructive),
        Commands::Secrets { command } => match command {
            SecretCommands::Check { .. } => cli("cli_secret", Effect::ReadOnly),
            SecretCommands::Rekey { dry_run, .. } => cli(
                "cli_secret",
                if *dry_run {
                    Effect::ReadOnly
                } else {
                    Effect::StateChanging
                },
            ),
        },
        Commands::Provider { command } => match command {
            ProviderCommands::List { .. }
            | ProviderCommands::Inspect { .. }
            | ProviderCommands::Schema { .. } => cli("cli_provider", Effect::ReadOnly),
            ProviderCommands::Test { write, .. } => cli(
                "cli_provider",
                if *write {
                    Effect::StateChanging
                } else {
                    Effect::ReadOnly
                },
            ),
            ProviderCommands::Adopt { apply, .. } => cli(
                "cli_provider",
                if *apply {
                    Effect::StateChanging
                } else {
                    Effect::ReadOnly
                },
            ),
            ProviderCommands::Status { .. } => already("provider_status", "catalog_operation"),
        },
        Commands::Config { .. } => cli("cli_config", Effect::ReadOnly),
        Commands::Reconcile {
            apply, rollback, ..
        } => {
            if *rollback {
                already("provider_rollback", "provider_use_case")
            } else if *apply {
                already("provider_apply", "provider_use_case")
            } else {
                already("provider_plan", "provider_use_case")
            }
        }
        Commands::Store {
            command: StoreCommands::Optimize { .. },
        } => cli("cli_store", Effect::StateChanging),
        Commands::Store {
            command: StoreCommands::Pull { .. },
        } => already("store_pull", "catalog_operation"),
        Commands::Store {
            command: StoreCommands::Serve { .. },
        } => already("store_serve", "catalog_operation"),
        Commands::Cache {
            command: CacheCommands::Push { dry_run, .. },
        } => cli(
            "cli_cache",
            if *dry_run {
                Effect::ReadOnly
            } else {
                Effect::StateChanging
            },
        ),
        Commands::Cache {
            command: CacheCommands::Serve { .. },
        } => already("cache_serve", "catalog_operation"),
        Commands::Graph { .. } => cli("cli_graph", Effect::ReadOnly),
        Commands::Export { .. } => cli("cli_export", Effect::ReadOnly),
        Commands::Bootstrap { .. } => cli("cli_bootstrap", Effect::Destructive),
        Commands::Init { .. } => cli("cli_init", Effect::StateChanging),
        Commands::Iso { .. } => cli("cli_iso", Effect::StateChanging),
        Commands::Watch { .. } => cli("cli_watch", Effect::ReadOnly),
        Commands::Sync { sync, command, .. } => match command {
            Some(SyncCommand::Status { .. }) => already("sync_status", "catalog_operation"),
            None => {
                if sync.dry_run || sync.plan {
                    already("sync_plan", "sync_use_case")
                } else {
                    already("sync_apply", "sync_use_case")
                }
            }
        },
        Commands::Daemon { command, .. } => match command {
            None => already("daemon", "daemon_runtime"),
            Some(DaemonCommands::Bridge { .. }) => already("daemon.bridge", "daemon_control"),
            Some(DaemonCommands::Status { all: true, .. }) => {
                already("daemon_fleet_status", "catalog_operation")
            }
            Some(DaemonCommands::Status { .. }) => already("daemon_status", "catalog_operation"),
            Some(DaemonCommands::Metrics { .. }) => already("daemon_metrics", "catalog_operation"),
            Some(DaemonCommands::Ownership { .. }) => {
                already("daemon_ownership", "catalog_operation")
            }
            Some(DaemonCommands::Events { .. }) => already("daemon_events", "catalog_operation"),
            Some(DaemonCommands::Trigger { .. }) => already("daemon_trigger", "catalog_operation"),
            Some(DaemonCommands::Pause { .. }) => already("daemon_pause", "catalog_operation"),
            Some(DaemonCommands::Resume { .. }) => already("daemon_resume", "catalog_operation"),
            Some(DaemonCommands::Reload { .. }) => already("daemon_reload", "catalog_operation"),
            Some(DaemonCommands::Drain { .. }) => already("daemon_drain", "catalog_operation"),
        },
    }
}

const fn already(capability: &'static str, mechanism: &'static str) -> CliPolicyClass {
    CliPolicyClass::AlreadyEnforced {
        capability,
        mechanism,
    }
}

const fn cli(id: &'static str, effect: Effect) -> CliPolicyClass {
    CliPolicyClass::Cli(CliCapabilitySpec::new(id, effect))
}

/// Authorizes a CLI-only command before dispatch; already-enforced commands
/// pass through without double evaluation.
///
/// CLI-only capabilities are host-agnostic: evaluation uses an empty host
/// list so scope-based rules and `max_hosts` do not apply.
pub fn authorize_command(
    governance: &Governance,
    command: &Commands,
) -> Result<CliPolicyClass, ApiError> {
    let class = classify_command(command);
    if let CliPolicyClass::Cli(spec) = class {
        let permit = evaluate_policy(
            &governance.actor,
            governance.policy.as_deref(),
            spec.id,
            &[],
            now(),
        )
        .map_err(ApiError::from)?;
        if permit.requires_approval {
            return Err(PolicyFailure::approval_required(format!(
                "CLI command capability '{}' requires an approval, which CLI-only utilities do not accept",
                spec.id
            ))
            .to_api_error());
        }
    }
    Ok(class)
}

fn effect_label(effect: Effect) -> &'static str {
    match effect {
        Effect::ReadOnly => "read_only",
        Effect::StateChanging => "state_changing",
        Effect::Destructive => "destructive",
    }
}

/// Audits a completed mutating CLI-only command through the daemon audit
/// store when it is active (or the legacy fallback in standalone mode).
pub async fn audit_cli_command(
    governance: &Governance,
    class: CliPolicyClass,
    outcome: &str,
) -> Result<(), ApiError> {
    let CliPolicyClass::Cli(spec) = class else {
        return Ok(());
    };
    if !spec.is_mutating() {
        return Ok(());
    }
    let Some(store) = &governance.audit_store else {
        return Ok(());
    };
    let entry = AuditEntry::new("local", AuditOperation::Cli, outcome)
        .with_actor(Some(governance.actor.clone()))
        .with_detail(format!(
            "cli {} effect={}",
            spec.id,
            effect_label(spec.effect)
        ));
    match store.record(entry).await {
        Ok(()) => Ok(()),
        Err(error) => {
            let strict = governance
                .policy
                .as_ref()
                .is_some_and(|policy| policy.has_system());
            if strict {
                Err(ApiError::from(error))
            } else {
                tracing::warn!(%error, "failed to record CLI audit entry");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use clap::Parser;

    use crate::commands::wiring::Governance;
    use crate::config::options::Cli;
    use crate::domain::actor::Actor;
    use crate::domain::audit::AuditEntry;
    use crate::domain::errors::NodError;
    use crate::domain::governance::{PolicyDocument, PolicySet};
    use crate::domain::ports::audit_store::AuditStorePort;

    fn parse(args: &[&str]) -> Commands {
        let mut argv = vec!["nod"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
            .unwrap_or_else(|error| panic!("failed to parse {args:?}: {error}"))
            .command
    }

    fn governance(actor: Actor, policy: Option<Arc<PolicySet>>) -> Governance {
        Governance {
            actor,
            policy,
            approvals: None,
            audit_store: None,
            state_dir: std::path::PathBuf::from("/var/lib/nod"),
            policy_loader: None,
        }
    }

    fn policy(raw: &str) -> Arc<PolicySet> {
        Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(raw).unwrap(),
        ))
    }

    fn actor(uid: u32, user: &str, agent: Option<&str>) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: Vec::new(),
            agent: agent.map(str::to_string),
        }
    }

    #[derive(Default)]
    struct RecordingAudit {
        entries: Mutex<Vec<AuditEntry>>,
    }

    #[async_trait]
    impl AuditStorePort for RecordingAudit {
        async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }

        async fn entries(
            &self,
            _host: Option<String>,
            _limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            Ok(Vec::new())
        }
    }

    /// Every CLI leaf command with its expected classification.
    fn samples() -> Vec<(&'static [&'static str], CliPolicyClass)> {
        let cli = |id, effect| CliPolicyClass::Cli(CliCapabilitySpec { id, effect });
        let enforced = |capability| CliPolicyClass::AlreadyEnforced {
            capability,
            mechanism: "test",
        };
        vec![
            (&["switch"], enforced("deploy_apply")),
            (&["test"], enforced("deploy_apply")),
            (&["boot"], enforced("deploy_apply")),
            (&["build"], cli("cli_build", Effect::StateChanging)),
            (&["check"], cli("cli_check", Effect::ReadOnly)),
            (
                &["mcp"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "mcp",
                    mechanism: "mcp_tool_policy",
                },
            ),
            (&["capabilities"], enforced("capabilities_list")),
            (
                &["approve"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "approval.create",
                    mechanism: "daemon_control",
                },
            ),
            (
                &["approvals"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "approval.list",
                    mechanism: "daemon_control",
                },
            ),
            (
                &["agent", "add", "ci"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "agent.add",
                    mechanism: "daemon_control",
                },
            ),
            (
                &["agent", "list"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "agent.list",
                    mechanism: "daemon_control",
                },
            ),
            (
                &["agent", "revoke", "ci"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "agent.revoke",
                    mechanism: "daemon_control",
                },
            ),
            (
                &["agent", "rotate", "ci"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "agent.rotate",
                    mechanism: "daemon_control",
                },
            ),
            (&["status"], enforced("fleet_status")),
            (&["diff"], enforced("fleet_diff")),
            (&["plan"], enforced("fleet_plan")),
            (&["rollback"], enforced("rollback_apply")),
            (&["drift"], enforced("fleet_drift")),
            (&["audit"], enforced("audit_list")),
            (
                &["audit", "--verify"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "audit.verify",
                    mechanism: "daemon_control",
                },
            ),
            (&["ssh"], cli("cli_ssh", Effect::Destructive)),
            (
                &["exec", "--", "true"],
                cli("cli_exec", Effect::Destructive),
            ),
            (&["dashboard"], cli("cli_dashboard", Effect::ReadOnly)),
            (&["inputs"], cli("cli_inputs", Effect::ReadOnly)),
            (&["metadata"], cli("cli_metadata", Effect::ReadOnly)),
            (&["update"], cli("cli_update", Effect::StateChanging)),
            (&["generations"], cli("cli_generations", Effect::ReadOnly)),
            (&["gc"], cli("cli_gc", Effect::Destructive)),
            (&["gc", "--dry-run"], cli("cli_gc", Effect::ReadOnly)),
            (&["copy"], cli("cli_copy", Effect::StateChanging)),
            (&["eval", "."], cli("cli_eval", Effect::ReadOnly)),
            (&["repl"], cli("cli_repl", Effect::ReadOnly)),
            (&["info"], cli("cli_info", Effect::ReadOnly)),
            (&["reboot"], cli("cli_reboot", Effect::Destructive)),
            (&["secrets", "check"], cli("cli_secret", Effect::ReadOnly)),
            (
                &["secrets", "rekey"],
                cli("cli_secret", Effect::StateChanging),
            ),
            (
                &["secrets", "rekey", "--dry-run"],
                cli("cli_secret", Effect::ReadOnly),
            ),
            (&["provider", "list"], cli("cli_provider", Effect::ReadOnly)),
            (
                &["provider", "inspect", "/bin/true"],
                cli("cli_provider", Effect::ReadOnly),
            ),
            (
                &["provider", "schema", "/bin/true"],
                cli("cli_provider", Effect::ReadOnly),
            ),
            (
                &["provider", "test", "/bin/true"],
                cli("cli_provider", Effect::ReadOnly),
            ),
            (
                &["provider", "test", "/bin/true", "--write"],
                cli("cli_provider", Effect::StateChanging),
            ),
            (
                &["provider", "adopt"],
                cli("cli_provider", Effect::ReadOnly),
            ),
            (
                &["provider", "adopt", "--apply"],
                cli("cli_provider", Effect::StateChanging),
            ),
            (&["provider", "status"], enforced("provider_status")),
            (&["config"], cli("cli_config", Effect::ReadOnly)),
            (
                &["reconcile"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "provider_plan",
                    mechanism: "test",
                },
            ),
            (
                &["reconcile", "--apply"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "provider_apply",
                    mechanism: "test",
                },
            ),
            (
                &["reconcile", "--rollback"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "provider_rollback",
                    mechanism: "test",
                },
            ),
            (
                &["store", "optimize"],
                cli("cli_store", Effect::StateChanging),
            ),
            (&["cache", "push"], cli("cli_cache", Effect::StateChanging)),
            (
                &["cache", "push", "--dry-run"],
                cli("cli_cache", Effect::ReadOnly),
            ),
            (&["graph"], cli("cli_graph", Effect::ReadOnly)),
            (&["export", "json"], cli("cli_export", Effect::ReadOnly)),
            (
                &["bootstrap", "target", "--ip", "10.0.0.1"],
                cli("cli_bootstrap", Effect::Destructive),
            ),
            (&["init"], cli("cli_init", Effect::StateChanging)),
            (&["iso"], cli("cli_iso", Effect::StateChanging)),
            (&["watch"], cli("cli_watch", Effect::ReadOnly)),
            (
                &["sync"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "sync_apply",
                    mechanism: "test",
                },
            ),
            (
                &["sync", "--dry-run"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "sync_plan",
                    mechanism: "test",
                },
            ),
            (&["sync", "status"], enforced("sync_status")),
            (
                &["daemon"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "daemon",
                    mechanism: "daemon_runtime",
                },
            ),
            (
                &["daemon", "bridge"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "daemon.bridge",
                    mechanism: "daemon_control",
                },
            ),
            (&["daemon", "status"], enforced("daemon_status")),
            (
                &["daemon", "status", "--all"],
                enforced("daemon_fleet_status"),
            ),
            (&["daemon", "metrics"], enforced("daemon_metrics")),
            (&["daemon", "ownership"], enforced("daemon_ownership")),
            (&["daemon", "events"], enforced("daemon_events")),
            (&["daemon", "trigger"], enforced("daemon_trigger")),
            (&["daemon", "pause"], enforced("daemon_pause")),
            (&["daemon", "resume"], enforced("daemon_resume")),
            (&["daemon", "reload"], enforced("daemon_reload")),
            (&["daemon", "drain"], enforced("daemon_drain")),
        ]
    }

    #[test]
    fn every_cli_command_and_subcommand_is_classified() {
        let samples = samples();
        for (args, expected) in &samples {
            let command = parse(args);
            let class = classify_command(&command);
            match (expected, class) {
                (CliPolicyClass::Cli(expected), CliPolicyClass::Cli(actual)) => {
                    assert_eq!(actual.id, expected.id, "args: {args:?}");
                    assert_eq!(actual.effect, expected.effect, "args: {args:?}");
                }
                (
                    CliPolicyClass::AlreadyEnforced {
                        capability: expected_capability,
                        ..
                    },
                    CliPolicyClass::AlreadyEnforced { capability, .. },
                ) => assert_eq!(capability, *expected_capability, "args: {args:?}"),
                (expected, actual) => {
                    panic!("classification mismatch for {args:?}: expected {expected:?}, got {actual:?}")
                }
            }
        }
        // Every sample with a distinct leaf is covered; duplicate flags share
        // a leaf and are checked above.
        assert!(samples.len() >= 60);
    }

    #[test]
    fn already_enforced_commands_are_not_evaluated_twice() {
        let deny = policy("version = 1\ndefault = \"deny\"\n");
        let governance = governance(actor(1000, "alice", None), Some(deny));
        for args in [
            &["switch"][..],
            &["capabilities"][..],
            &["sync"][..],
            &["reconcile", "--rollback"][..],
            &["provider", "status"][..],
            &["daemon", "status"][..],
            &["audit"][..],
            &["approve"][..],
            &["agent", "add", "ci"][..],
        ] {
            let command = parse(args);
            let class = authorize_command(&governance, &command)
                .unwrap_or_else(|error| panic!("{args:?} should not be re-evaluated: {error}"));
            assert!(matches!(class, CliPolicyClass::AlreadyEnforced { .. }));
        }
    }

    #[test]
    fn cli_only_capabilities_allow_deny_and_effect_classes() {
        let alice = actor(1000, "alice", None);
        let no_policy = governance(alice.clone(), None);
        for args in [
            &["build"][..],
            &["check"][..],
            &["reboot"][..],
            &["secrets", "rekey"][..],
            &["provider", "adopt", "--apply"][..],
        ] {
            assert!(authorize_command(&no_policy, &parse(args)).is_ok());
        }

        let deny = policy("version = 1\ndefault = \"deny\"\n");
        let denied = governance(alice.clone(), Some(deny));
        for args in [
            &["build"][..],
            &["check"][..],
            &["reboot"][..],
            &["secrets", "check"][..],
        ] {
            let error = authorize_command(&denied, &parse(args)).unwrap_err();
            assert_eq!(error.body.code, "policy.denied", "args: {args:?}");
        }

        let allow_all = policy(
            r#"version = 1
default = "deny"

[[rules]]
id = "cli-all"
actors = ["user:alice"]
capabilities = ["cli_*"]
effect = "allow"
"#,
        );
        let allowed = governance(alice, Some(allow_all));
        for args in [
            &["build"][..],
            &["check"][..],
            &["reboot"][..],
            &["secrets", "rekey"][..],
        ] {
            assert!(authorize_command(&allowed, &parse(args)).is_ok());
        }
    }

    #[test]
    fn cli_policy_uses_the_resolved_agent_actor() {
        let allow_ci = policy(
            r#"version = 1
default = "deny"

[[rules]]
id = "ci-eval"
actors = ["agent:ci"]
capabilities = ["cli_eval"]
effect = "allow"
"#,
        );
        let ci = governance(actor(1000, "alice", Some("ci")), Some(allow_ci.clone()));
        assert!(authorize_command(&ci, &parse(&["eval", "."])).is_ok());

        let other = governance(actor(1000, "alice", Some("other")), Some(allow_ci.clone()));
        let error = authorize_command(&other, &parse(&["eval", "."])).unwrap_err();
        assert_eq!(error.body.code, "policy.denied");

        let human = governance(actor(1000, "alice", None), Some(allow_ci));
        let error = authorize_command(&human, &parse(&["eval", "."])).unwrap_err();
        assert_eq!(error.body.code, "policy.denied");
    }

    #[test]
    fn require_approval_for_cli_only_capability_is_refused() {
        let policy = policy(
            r#"version = 1
default = "deny"

[[rules]]
id = "approve-build"
actors = ["*"]
capabilities = ["cli_build"]
effect = "require_approval"
"#,
        );
        let governance = governance(actor(1000, "alice", None), Some(policy));
        let error = authorize_command(&governance, &parse(&["build"])).unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
    }

    #[tokio::test]
    async fn mutating_cli_only_commands_are_audited_and_read_only_are_not() {
        let store = Arc::new(RecordingAudit::default());
        let mut governance = governance(actor(1000, "alice", None), None);
        governance.audit_store = Some(store.clone());

        let build = parse(&["build"]);
        let class = authorize_command(&governance, &build).unwrap();
        audit_cli_command(&governance, class, "completed")
            .await
            .unwrap();
        {
            let entries = store.entries.lock().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].operation, AuditOperation::Cli);
            assert_eq!(entries[0].outcome, "completed");
            assert!(entries[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("cli_build")));
            assert_eq!(
                entries[0].actor.as_ref().map(|actor| actor.user.as_str()),
                Some("alice")
            );
        }

        let check = parse(&["check"]);
        let class = authorize_command(&governance, &check).unwrap();
        audit_cli_command(&governance, class, "completed")
            .await
            .unwrap();
        assert_eq!(store.entries.lock().unwrap().len(), 1);
    }
}
