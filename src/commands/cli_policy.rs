//! CLI surface policy classification (H5).
//!
//! Every CLI command and subcommand is classified here. Commands already
//! authorized by a catalog operation, sync/integration use case, daemon control
//! method or MCP tool policy are mapped explicitly and not evaluated a second
//! time. CLI-only utilities are authorized with a host-agnostic capability
//! (`cli_*`) through the same `evaluate_policy` engine as everything else;
//! mutating CLI-only commands are audited through the daemon audit store when
//! it is active.

use crate::application::catalog::{
    cli_operation, cli_operation_by_capability, cli_ops, spec as catalog_spec, CapabilityGroup,
    CapabilityId, CliOperationSpec, Effect,
};
use crate::application::contract::ApiError;
use crate::application::governance::{evaluate_policy, PolicyFailure};
use crate::commands::wiring::Governance;
use crate::config::options::{
    CacheCommands, Commands, ConfigCommands, DaemonCommands, IntegrationCommands, ProviderCommands,
    SecretCommands, StoreCommands, SyncCommand,
};
use crate::domain::audit::{AuditEntry, AuditOperation};
use crate::domain::ports::approval_store::ApprovalTargetPolicy;
use crate::domain::time::now;

/// One CLI-only capability classification derived from the metadata registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CliCapabilitySpec {
    /// Stable policy capability id (`cli_*`).
    pub id: &'static str,
    /// Envelope operation id.
    pub operation: &'static str,
    /// Effect class for authorization, audit and documentation.
    pub effect: Effect,
    /// Grouping metadata from the descriptor table.
    pub group: CapabilityGroup,
    /// Approval/plan-binding metadata from the descriptor table.
    pub approval: ApprovalTargetPolicy,
}

impl CliCapabilitySpec {
    const fn from_operation(row: &CliOperationSpec, effect: Effect) -> Self {
        Self {
            id: row.capability,
            operation: row.operation,
            effect,
            group: row.group,
            approval: row.approval,
        }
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
            already_catalog(CapabilityId::DeployApply)
        }
        Commands::Build {
            distributed: args, ..
        } => {
            if args.status {
                already_catalog(CapabilityId::BuildStatus)
            } else if args.cancel {
                already_catalog(CapabilityId::BuildCancel)
            } else if args.plan {
                already_catalog(CapabilityId::BuildPlan)
            } else {
                cli_op(cli_ops::BUILD, None)
            }
        }
        Commands::Check { .. } => cli_op(cli_ops::CHECK, None),
        Commands::Mcp { .. } => already_control(cli_ops::MCP),
        Commands::Capabilities => already_catalog(CapabilityId::CapabilitiesList),
        Commands::Approve { .. } => already_control(cli_ops::APPROVE),
        Commands::Approvals { .. } => already_control(cli_ops::APPROVALS),
        Commands::Agent { command } => match command {
            crate::config::options::AgentCommands::Add { .. } => {
                already_control(cli_ops::AGENT_ADD)
            }
            crate::config::options::AgentCommands::List { .. } => {
                already_control(cli_ops::AGENT_LIST)
            }
            crate::config::options::AgentCommands::Revoke { .. } => {
                already_control(cli_ops::AGENT_REVOKE)
            }
            crate::config::options::AgentCommands::Rotate { .. } => {
                already_control(cli_ops::AGENT_ROTATE)
            }
        },
        Commands::Status { .. } => already_catalog(CapabilityId::FleetStatus),
        Commands::Diff { .. } => already_catalog(CapabilityId::FleetDiff),
        Commands::Plan { .. } => already_catalog(CapabilityId::FleetPlan),
        Commands::Rollback { .. } => already_catalog(CapabilityId::RollbackApply),
        Commands::Drift { .. } => already_catalog(CapabilityId::FleetDrift),
        Commands::Coordinator { command } => match command {
            crate::config::options::CoordinatorCommands::Status { .. } => {
                already_catalog(CapabilityId::CoordinatorStatus)
            }
            crate::config::options::CoordinatorCommands::Nodes { .. } => {
                already_catalog(CapabilityId::CoordinatorNodes)
            }
            crate::config::options::CoordinatorCommands::Queue { .. } => {
                already_catalog(CapabilityId::CoordinatorQueue)
            }
            crate::config::options::CoordinatorCommands::Leases { .. } => {
                already_catalog(CapabilityId::CoordinatorLeases)
            }
            crate::config::options::CoordinatorCommands::Enrollment { command } => match command {
                crate::config::options::EnrollmentCommands::Status { .. } => {
                    already_catalog(CapabilityId::EnrollmentStatus)
                }
                crate::config::options::EnrollmentCommands::Token { command } => match command {
                    crate::config::options::EnrollmentTokenCommands::Issue { .. } => {
                        already_catalog(CapabilityId::EnrollmentTokenIssue)
                    }
                    crate::config::options::EnrollmentTokenCommands::List { .. } => {
                        already_catalog(CapabilityId::EnrollmentTokens)
                    }
                    crate::config::options::EnrollmentTokenCommands::Revoke { .. } => {
                        already_catalog(CapabilityId::EnrollmentTokenRevoke)
                    }
                },
                crate::config::options::EnrollmentCommands::Device { command } => match command {
                    crate::config::options::EnrollmentDeviceCommands::List { .. } => {
                        already_catalog(CapabilityId::EnrollmentDevices)
                    }
                    crate::config::options::EnrollmentDeviceCommands::Accept { .. } => {
                        already_catalog(CapabilityId::EnrollmentDeviceAccept)
                    }
                    crate::config::options::EnrollmentDeviceCommands::Reject { .. } => {
                        already_catalog(CapabilityId::EnrollmentDeviceReject)
                    }
                },
            },
        },
        Commands::Audit { verify: true, .. } => already_control(cli_ops::AUDIT_VERIFY),
        Commands::Audit { verify: false, .. } => already_catalog(CapabilityId::AuditList),
        Commands::Exec { .. } => cli_op(cli_ops::EXEC, None),
        Commands::Dashboard { .. } => cli_op(cli_ops::DASHBOARD, None),
        Commands::Inputs { .. } => cli_op(cli_ops::INPUTS, None),
        Commands::Metadata { .. } => cli_op(cli_ops::METADATA, None),
        Commands::Update { .. } => cli_op(cli_ops::UPDATE, None),
        Commands::Generations { .. } => cli_op(cli_ops::GENERATIONS, None),
        Commands::Gc { dry_run, .. } => cli_op(
            cli_ops::GC,
            if *dry_run {
                Some(Effect::ReadOnly)
            } else {
                None
            },
        ),
        Commands::Copy { .. } => cli_op(cli_ops::COPY, None),
        Commands::Eval { .. } => cli_op(cli_ops::EVAL, None),
        Commands::Info { .. } => cli_op(cli_ops::INFO, None),
        Commands::Reboot { .. } => cli_op(cli_ops::REBOOT, None),
        Commands::Secrets { command } => match command {
            SecretCommands::Check { .. } => cli_op(cli_ops::SECRETS_CHECK, None),
            SecretCommands::Rekey { dry_run, .. } => cli_op(
                cli_ops::SECRETS_REKEY,
                if *dry_run {
                    Some(Effect::ReadOnly)
                } else {
                    None
                },
            ),
        },
        Commands::Provider { command } => match command {
            ProviderCommands::List { .. } => cli_op(cli_ops::PROVIDER_LIST, None),
            ProviderCommands::Inspect { .. } => cli_op(cli_ops::PROVIDER_INSPECT, None),
            ProviderCommands::Schema { .. } => cli_op(cli_ops::PROVIDER_SCHEMA, None),
            ProviderCommands::Test { write, .. } => cli_op(
                cli_ops::PROVIDER_TEST,
                if *write {
                    Some(Effect::StateChanging)
                } else {
                    None
                },
            ),
        },
        Commands::Integration { command } => match command {
            IntegrationCommands::Status { .. } => already_catalog(CapabilityId::IntegrationStatus),
            IntegrationCommands::Plan { .. } => already_catalog(CapabilityId::IntegrationPlan),
            IntegrationCommands::Apply { .. } => already_catalog(CapabilityId::IntegrationApply),
            IntegrationCommands::Rollback { .. } => {
                already_catalog(CapabilityId::IntegrationRollback)
            }
            IntegrationCommands::Check { .. } => already_catalog(CapabilityId::IntegrationCheck),
            IntegrationCommands::Adopt { apply, .. } => cli_op(
                cli_ops::INTEGRATION_ADOPT,
                if *apply {
                    Some(Effect::StateChanging)
                } else {
                    None
                },
            ),
        },
        Commands::Config {
            command: Some(ConfigCommands::Check { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigCheck),
        Commands::Config {
            command: Some(ConfigCommands::Explain { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigExplain),
        Commands::Config {
            command:
                Some(
                    ConfigCommands::Set { .. }
                    | ConfigCommands::Add { .. }
                    | ConfigCommands::Override { .. }
                    | ConfigCommands::Retract { .. }
                    | ConfigCommands::Propose { .. }
                    | ConfigCommands::Undo { .. }
                    | ConfigCommands::ExcludeModule { .. }
                    | ConfigCommands::Remove { .. }
                    | ConfigCommands::Refresh { .. }
                    | ConfigCommands::Adopt { .. },
                ),
            ..
        } => already_catalog(CapabilityId::ConfigPropose),
        Commands::Config {
            command: Some(ConfigCommands::Init { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigInit),
        Commands::Config {
            command: Some(ConfigCommands::Commit { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigCommit),
        Commands::Config {
            command: Some(ConfigCommands::Freeze { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigFreeze),
        Commands::Config {
            command: Some(ConfigCommands::Gate { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigGate),
        Commands::Config {
            command: Some(ConfigCommands::Release { .. } | ConfigCommands::Detach { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigHandover),
        Commands::Config {
            command: Some(ConfigCommands::Export { .. }),
            ..
        } => already_catalog(CapabilityId::ConfigExport),
        Commands::Config { command: None, .. } => cli_op(cli_ops::CONFIG, None),
        Commands::Store {
            command: StoreCommands::Optimize { .. },
        } => cli_op(cli_ops::STORE_OPTIMIZE, None),
        Commands::Store {
            command: StoreCommands::Push { dry_run, .. },
        } => cli_op(
            cli_ops::STORE_PUSH,
            if *dry_run {
                Some(Effect::ReadOnly)
            } else {
                None
            },
        ),
        Commands::Store {
            command: StoreCommands::Pull { .. },
        } => already_catalog(CapabilityId::StorePull),
        Commands::Store {
            command: StoreCommands::Serve { .. },
        } => already_catalog(CapabilityId::StoreServe),
        Commands::Cache { command } => match command {
            CacheCommands::Status { .. } => already_catalog(CapabilityId::CacheStatus),
            CacheCommands::Push { .. } => already_catalog(CapabilityId::CachePush),
            CacheCommands::Verify { .. } => already_catalog(CapabilityId::CacheVerify),
            CacheCommands::Scrub { .. } => already_catalog(CapabilityId::CacheScrub),
            CacheCommands::Repair { .. } => already_catalog(CapabilityId::CacheRepair),
            CacheCommands::Gc { .. } => already_catalog(CapabilityId::CacheGc),
            CacheCommands::Pin { .. } => already_catalog(CapabilityId::CachePin),
            CacheCommands::Unpin { .. } => already_catalog(CapabilityId::CacheUnpin),
            CacheCommands::Export { .. } => already_catalog(CapabilityId::CacheExport),
            CacheCommands::Delete { .. } => already_catalog(CapabilityId::CacheDelete),
            CacheCommands::RebuildIndex { .. } => already_catalog(CapabilityId::CacheRebuildIndex),
            CacheCommands::Peers { .. } => already_catalog(CapabilityId::CachePeers),
            CacheCommands::Fetch { .. } => already_catalog(CapabilityId::CacheFetch),
            CacheCommands::Prefetch { .. } => already_catalog(CapabilityId::CachePrefetch),
            CacheCommands::Keys { args } => match args.first().map(String::as_str) {
                Some("rotate") => already_catalog(CapabilityId::CacheKeyRotate),
                Some("retire") => already_catalog(CapabilityId::CacheKeyRetire),
                Some("revoke") => already_catalog(CapabilityId::CacheKeyRevoke),
                _ => already_catalog(CapabilityId::CacheKeys),
            },
            CacheCommands::Serve { .. } => already_catalog(CapabilityId::CacheServe),
        },
        Commands::Authority { command } => match command {
            crate::config::options::AuthorityCommands::Status { .. } => {
                already_catalog(CapabilityId::ReleaseAuthorizationStatus)
            }
            crate::config::options::AuthorityCommands::Verify { .. } => {
                already_catalog(CapabilityId::ReleaseAuthorizationVerify)
            }
            crate::config::options::AuthorityCommands::Keygen { .. } => {
                cli_op(cli_ops::AUTHORITY_KEYGEN, Some(Effect::StateChanging))
            }
            crate::config::options::AuthorityCommands::Sign { .. } => {
                cli_op(cli_ops::AUTHORITY_SIGN, Some(Effect::StateChanging))
            }
            crate::config::options::AuthorityCommands::StatementSign { .. } => cli_op(
                cli_ops::AUTHORITY_STATEMENT_SIGN,
                Some(Effect::StateChanging),
            ),
        },
        Commands::Graph { .. } => cli_op(cli_ops::GRAPH, None),
        Commands::Export { .. } => cli_op(cli_ops::EXPORT, None),
        Commands::Init { .. } => cli_op(cli_ops::INIT, None),
        Commands::Iso { .. } => cli_op(cli_ops::ISO, None),
        Commands::Watch { .. } => cli_op(cli_ops::WATCH, None),
        Commands::Sync { sync, command, .. } => match command {
            Some(SyncCommand::Status { .. }) => already_catalog(CapabilityId::SyncStatus),
            Some(SyncCommand::PullStatus) => already_catalog(CapabilityId::PullStatus),
            Some(SyncCommand::Rollback { .. }) => already_catalog(CapabilityId::SyncRollback),
            None => {
                if sync.dry_run || sync.plan {
                    already_catalog(CapabilityId::SyncPlan)
                } else {
                    already_catalog(CapabilityId::SyncApply)
                }
            }
        },
        Commands::Daemon { command, .. } => match command {
            None => already_control(cli_ops::DAEMON),
            Some(DaemonCommands::Status { all: true, .. }) => {
                already_catalog(CapabilityId::DaemonFleetStatus)
            }
            Some(DaemonCommands::Status { .. }) => already_catalog(CapabilityId::DaemonStatus),
            Some(DaemonCommands::Metrics { .. }) => already_catalog(CapabilityId::DaemonMetrics),
            Some(DaemonCommands::Ownership { .. }) => {
                already_catalog(CapabilityId::DaemonOwnership)
            }
            Some(DaemonCommands::Events { .. }) => already_catalog(CapabilityId::DaemonEvents),
            Some(DaemonCommands::Trigger { .. }) => already_catalog(CapabilityId::DaemonTrigger),
            Some(DaemonCommands::Pause { .. }) => already_catalog(CapabilityId::DaemonPause),
            Some(DaemonCommands::Resume { .. }) => already_catalog(CapabilityId::DaemonResume),
            Some(DaemonCommands::Reload { .. }) => already_catalog(CapabilityId::DaemonReload),
            Some(DaemonCommands::Drain { .. }) => already_catalog(CapabilityId::DaemonDrain),
        },
    }
}

fn already_catalog(id: CapabilityId) -> CliPolicyClass {
    let spec = catalog_spec(id);
    CliPolicyClass::AlreadyEnforced {
        capability: spec.id.as_str(),
        mechanism: "catalog_operation",
    }
}

fn already_control(operation: &'static str) -> CliPolicyClass {
    let row = cli_operation(operation).expect("control operation metadata must exist");
    CliPolicyClass::AlreadyEnforced {
        capability: row.capability,
        mechanism: row.mechanism,
    }
}

fn cli_op(operation: &'static str, effect: Option<Effect>) -> CliPolicyClass {
    let row = cli_operation(operation).expect("CLI operation metadata must exist");
    CliPolicyClass::Cli(CliCapabilitySpec::from_operation(
        row,
        effect.unwrap_or(row.effect),
    ))
}

/// Envelope operation id for a CLI command, derived from the shared metadata.
/// Operation id for a distributed `nod build` invocation (CLI-only mutating).
pub fn operation_id_for_distributed_build(_distributed: bool) -> &'static str {
    "build"
}

pub fn operation_id(command: &Commands) -> &'static str {
    match classify_command(command) {
        CliPolicyClass::Cli(spec) => spec.operation,
        CliPolicyClass::AlreadyEnforced { capability, .. } => {
            if let Ok(id) = capability.parse::<CapabilityId>() {
                id.as_str()
            } else {
                cli_operation_by_capability(capability)
                    .map(|row| row.operation)
                    .unwrap_or(capability)
            }
        }
    }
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
    let entry = AuditEntry::new("local", AuditOperation::cli(), outcome)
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
            shutdown_handles: Arc::new(std::sync::Mutex::new(Vec::new())),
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
        let cli = |id, effect| {
            CliPolicyClass::Cli(CliCapabilitySpec {
                id,
                operation: "",
                effect,
                group: CapabilityGroup::Cli,
                approval: ApprovalTargetPolicy::unsupported(),
            })
        };
        let enforced = |capability| CliPolicyClass::AlreadyEnforced {
            capability,
            mechanism: "test",
        };
        vec![
            (&["switch"], enforced("deploy_apply")),
            (&["test"], enforced("deploy_apply")),
            (&["boot"], enforced("deploy_apply")),
            (&["build"], cli("cli_build", Effect::StateChanging)),
            (
                &["build", "--plan"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "build_plan",
                    mechanism: "catalog_operation",
                },
            ),
            (
                &["build", "--status"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "build_status",
                    mechanism: "catalog_operation",
                },
            ),
            (
                &["build", "--cancel", "--campaign", "c1"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "build_cancel",
                    mechanism: "catalog_operation",
                },
            ),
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
            (&["coordinator", "status"], enforced("coordinator_status")),
            (&["coordinator", "nodes"], enforced("coordinator_nodes")),
            (&["coordinator", "queue"], enforced("coordinator_queue")),
            (&["coordinator", "leases"], enforced("coordinator_leases")),
            (
                &["audit", "--verify"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "audit.verify",
                    mechanism: "daemon_control",
                },
            ),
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
                &["integration", "adopt"],
                cli("cli_integration", Effect::ReadOnly),
            ),
            (
                &["integration", "adopt", "--apply"],
                cli("cli_integration", Effect::StateChanging),
            ),
            (&["integration", "status"], enforced("integration_status")),
            (
                &["integration", "plan", "example"],
                enforced("integration_plan"),
            ),
            (
                &["integration", "apply", "example"],
                enforced("integration_apply"),
            ),
            (
                &["integration", "rollback", "example"],
                enforced("integration_rollback"),
            ),
            (&["integration", "check"], enforced("integration_check")),
            (&["config"], cli("cli_config", Effect::ReadOnly)),
            (
                &["config", "check"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "config_check",
                    mechanism: "catalog_operation",
                },
            ),
            (
                &["config", "explain", "services.nginx.enable"],
                CliPolicyClass::AlreadyEnforced {
                    capability: "config_explain",
                    mechanism: "catalog_operation",
                },
            ),
            (
                &[
                    "config",
                    "set",
                    "services.nginx.enable",
                    "true",
                    "--on",
                    "alpha",
                    "--reason",
                    "enable",
                ],
                enforced("config_propose"),
            ),
            (
                &[
                    "config",
                    "add",
                    "services.nginx.package",
                    "--str",
                    "x",
                    "--on",
                    "alpha",
                    "--reason",
                    "add",
                ],
                enforced("config_propose"),
            ),
            (
                &[
                    "config",
                    "override",
                    "services.nginx.enable",
                    "true",
                    "--on",
                    "alpha",
                    "--reason",
                    "override",
                    "--dry-run",
                ],
                enforced("config_propose"),
            ),
            (
                &[
                    "config",
                    "retract",
                    "set-services-nginx-enable-0123abcd",
                    "--reason",
                    "retract",
                ],
                enforced("config_propose"),
            ),
            (
                &["config", "propose", "--file", "changes.json"],
                enforced("config_propose"),
            ),
            (
                &["store", "optimize"],
                cli("cli_store", Effect::StateChanging),
            ),
            (&["store", "push"], cli("cli_store", Effect::StateChanging)),
            (
                &["store", "push", "--dry-run"],
                cli("cli_store", Effect::ReadOnly),
            ),
            (
                &[
                    "store",
                    "pull",
                    "--root",
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
                    "--source",
                    "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c=nod-iroh:v1:ticket",
                ],
                enforced("store_pull"),
            ),
            (
                &[
                    "store",
                    "serve",
                    "--root",
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
                ],
                enforced("store_serve"),
            ),
            (&["cache", "status"], enforced("cache_status")),
            (
                &[
                    "cache",
                    "push",
                    "--path",
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
                ],
                enforced("cache_push"),
            ),
            (&["cache", "verify"], enforced("cache_verify")),
            (&["cache", "scrub"], enforced("cache_scrub")),
            (&["cache", "repair", "--dry-run"], enforced("cache_repair")),
            (&["cache", "repair"], enforced("cache_repair")),
            (&["cache", "gc", "--dry-run"], enforced("cache_gc")),
            (
                &[
                    "cache",
                    "pin",
                    "--path",
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
                ],
                enforced("cache_pin"),
            ),
            (
                &["cache", "unpin", "--owner", "alice"],
                enforced("cache_unpin"),
            ),
            (
                &["cache", "export", "--destination", "/tmp/export"],
                enforced("cache_export"),
            ),
            (
                &["cache", "delete", "--namespace-delete"],
                enforced("cache_delete"),
            ),
            (&["cache", "rebuild-index"], enforced("cache_rebuild_index")),
            (&["cache", "peers"], enforced("cache_peers")),
            (
                &[
                    "cache",
                    "fetch",
                    "--path",
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
                ],
                enforced("cache_fetch"),
            ),
            (
                &[
                    "cache",
                    "prefetch",
                    "--path",
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
                ],
                enforced("cache_prefetch"),
            ),
            (&["cache", "keys"], enforced("cache_keys")),
            (&["cache", "keys", "status"], enforced("cache_keys")),
            (
                &["cache", "keys", "rotate", "--new-key", "key-new-2"],
                enforced("cache_key_rotate"),
            ),
            (
                &["cache", "keys", "retire", "--key", "key-old-1"],
                enforced("cache_key_retire"),
            ),
            (
                &["cache", "keys", "revoke", "--key", "key-old-1"],
                enforced("cache_key_revoke"),
            ),
            (
                &[
                    "cache",
                    "serve",
                    "--hash",
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                ],
                enforced("cache_serve"),
            ),
            (
                &["authority", "status"],
                enforced("release_authorization_status"),
            ),
            (
                &["authority", "verify", "--document", "/tmp/auth.json"],
                enforced("release_authorization_verify"),
            ),
            (
                &[
                    "authority",
                    "keygen",
                    "--key-out",
                    "/tmp/key.json",
                    "--public-key-out",
                    "/tmp/key.pub",
                ],
                cli("cli_authority_keygen", Effect::StateChanging),
            ),
            (
                &[
                    "authority",
                    "sign",
                    "--statement",
                    "/tmp/statement.json",
                    "--key",
                    "/tmp/key.json",
                    "--builder-key",
                    "1111111111111111111111111111111111111111111111111111111111111111",
                    "--release",
                    "1",
                    "--out",
                    "/tmp/auth.json",
                ],
                cli("cli_authority_sign", Effect::StateChanging),
            ),
            (
                &[
                    "authority",
                    "statement-sign",
                    "--draft",
                    "/tmp/draft.json",
                    "--key",
                    "/tmp/key.json",
                    "--out",
                    "/tmp/statement.json",
                ],
                cli("cli_authority_statement_sign", Effect::StateChanging),
            ),
            (&["graph"], cli("cli_graph", Effect::ReadOnly)),
            (&["export", "json"], cli("cli_export", Effect::ReadOnly)),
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
    fn every_cli_command_has_a_derived_operation_id() {
        for (args, _) in samples() {
            let command = parse(args);
            let operation = operation_id(&command);
            assert!(!operation.is_empty(), "args: {args:?}");
            let class = classify_command(&command);
            if let CliPolicyClass::Cli(spec) = class {
                assert_eq!(operation, spec.operation, "args: {args:?}");
            }
        }
    }

    #[test]
    fn already_enforced_commands_are_not_evaluated_twice() {
        let deny = policy("version = 1\ndefault = \"deny\"\n");
        let governance = governance(actor(1000, "alice", None), Some(deny));
        for args in [
            &["switch"][..],
            &["capabilities"][..],
            &["sync"][..],
            &["integration", "rollback", "example"][..],
            &["integration", "status"][..],
            &["daemon", "status"][..],
            &["store", "pull", "--root", "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root", "--source", "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c=nod-iroh:v1:ticket"][..],
            &["store", "serve", "--root", "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root"][..],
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
            &["integration", "adopt", "--apply"][..],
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
            assert_eq!(entries[0].operation, AuditOperation::cli());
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
