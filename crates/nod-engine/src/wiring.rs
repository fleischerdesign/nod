//! Presentation-layer composition root (ADR-008).
//!
//! `main` is the only place concrete adapters are wired into the port-holding
//! [`AppContext`]. The application layer (context.rs) holds only the container
//! over `dyn Trait` ports and never imports concrete adapters (ADR-001); this
//! module owns that concrete construction and is invoked from each command arm
//! in `main.rs`.

use std::path::Path;
use std::sync::Arc;

use nod_application::context::AppContext;
use nod_application::contract::ApiError;
use nod_application::operations::OperationsContext;
use nod_domain::actor::Actor;
use nod_domain::config::CliOverrides;
use nod_domain::control::ResolvedDaemonTarget;
use nod_domain::errors::NodError;
use nod_domain::governance::PolicySet;
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};
use nod_domain::ports::policy_loader::PolicyLoaderPort;
use nod_infrastructure::config::policy::FilePolicyLoader;
use nod_infrastructure::config::provider_declarations::FleetProviderDeclarations;
pub use nod_infrastructure::config::runtime::default_state_dir;
use nod_infrastructure::config::toml_config::TomlConfigStore;
use nod_infrastructure::control::{agent_token_from_env, local_daemon_socket, DaemonClient};
use nod_infrastructure::deployment::local_deployer::LocalDeployer;
use nod_infrastructure::deployment::ssh_cli_deployer::SshCliDeployer;
use nod_infrastructure::git::CliGit;
use nod_infrastructure::identity;
use nod_infrastructure::input_files::LocalInputFiles;
use nod_infrastructure::nix::cli_evaluator::NixCliEvaluator;
use nod_infrastructure::nix::cli_flake::NixCliFlakeStore;
use nod_infrastructure::nix::closure_diff::CliClosureDiff;
use nod_infrastructure::process_runner::OsProcessRunner;
use nod_infrastructure::provider::process::ProcessProviderFactory;
use nod_infrastructure::provision::NixosAnywhereProvisioner;
use nod_infrastructure::secret::PluggableSecretStore;
use nod_infrastructure::state::{DaemonApprovalStore, DaemonAuditStore, FileApprovalStore};
use nod_infrastructure::state::{FileSyncLock, JsonSyncStateStore, SyncLock};
use nod_infrastructure::storage::json_audit_store::JsonAuditStore;
use nod_infrastructure::storage::provider_state::FileProviderState;
use nod_infrastructure::system::OsSystemPort;

/// composition root: `main` calls it for every command arm and passes the
/// resulting context into `execute`.
///
/// Whereas [`AppContext::new`] takes arbitrary ports (for tests and
/// dependency-free contexts), `production` binds the real evaluator, both
/// deployers, [`TomlConfigStore`] as the `ConfigStorePort`,
/// [`JsonAuditStore`] as the `AuditStorePort`, [`NixCliFlakeStore`] as
/// the `FlakePort`, [`PluggableSecretStore`] as the `SecretPort`, and
/// [`NixosAnywhereProvisioner`] as the `ProvisionerPort`.
pub fn production(flake_path: &Path, cli_overrides: CliOverrides) -> Result<AppContext, NodError> {
    let local = Arc::new(LocalDeployer::new());
    let ssh = Arc::new(SshCliDeployer::new());
    Ok(
        AppContext::new(Arc::new(NixCliEvaluator::new()), local.clone(), ssh.clone())
            .with_actor(identity::current_actor())
            .with_config_store(Arc::new(TomlConfigStore::new(flake_path, cli_overrides)?))
            .with_audit_store(Arc::new(JsonAuditStore::from_env()))
            .with_flake_port(Arc::new(NixCliFlakeStore::new()))
            .with_secret_port(Arc::new(PluggableSecretStore::new()))
            .with_provisioner_port(Arc::new(NixosAnywhereProvisioner::new()))
            .with_stores(local, ssh)
            .with_closure_diff(Arc::new(CliClosureDiff::new()))
            .with_sync_lock(Arc::new(FileSyncLock::new()))
            .with_provider_declarations(Arc::new(FleetProviderDeclarations::new()))
            .with_provider_state(Arc::new(FileProviderState::new()))
            .with_provider_factory(Arc::new(ProcessProviderFactory::new()))
            .with_process_runner(Arc::new(OsProcessRunner))
            .with_input_files(Arc::new(LocalInputFiles))
            .with_system(Arc::new(OsSystemPort)),
    )
}

/// Governance state loaded once per process (actor, policy, approvals, state dir).
#[derive(Clone)]
pub struct Governance {
    /// Authenticated actor of this process.
    pub actor: Actor,
    /// Parsed governance policy, when one was configured.
    pub policy: Option<Arc<PolicySet>>,
    /// Approval store in the shared state directory.
    pub approvals: Option<Arc<dyn ApprovalStorePort>>,
    /// Daemon-first signed audit store with standalone legacy fallback.
    pub audit_store: Option<Arc<dyn AuditStorePort>>,
    /// Shared state directory for approvals and reconciler state.
    pub state_dir: std::path::PathBuf,
    /// Policy loader used to reload the system+local policy set.
    pub policy_loader: Option<Arc<dyn PolicyLoaderPort>>,
}

impl Governance {
    /// Loads governance from the CLI/env policy path and `.nod.toml`
    /// `[defaults].policy`, resolving the current actor and approval store.
    ///
    /// CLI commands resolve config relative to the invocation cwd.
    pub fn load(cli_policy: Option<&Path>) -> Result<Self, NodError> {
        Self::load_from(cli_policy, Path::new("."))
    }

    /// Loads governance with `.nod.toml` discovery starting at `search_start`.
    ///
    /// `nod mcp --flake PATH` uses the resolved flake root here so a policy
    /// configured in the flake's `.nod.toml` is honoured and a foreign cwd
    /// config cannot affect (or break) MCP startup. Explicit `--policy` /
    /// `NOD_POLICY` still wins over `[defaults].policy`.
    pub fn load_from(cli_policy: Option<&Path>, search_start: &Path) -> Result<Self, NodError> {
        let loader: Arc<dyn PolicyLoaderPort> =
            Arc::new(FilePolicyLoader::new(cli_policy, search_start));
        let policy_set = loader.load()?;
        let policy = if policy_set.is_empty() {
            None
        } else {
            Some(Arc::new(policy_set))
        };
        let state_dir = default_state_dir();
        let approvals = default_approval_store(policy.as_ref(), &state_dir);
        let audit_store = default_audit_store(policy.as_ref(), &state_dir);
        Ok(Self {
            actor: identity::current_actor(),
            policy,
            approvals: Some(approvals),
            audit_store: Some(audit_store),
            state_dir,
            policy_loader: Some(loader),
        })
    }

    /// Reloads the effective system+local policy set using the configured
    /// loader. Invalid policy fails closed and leaves the caller's copy intact.
    pub fn reload_policy(&self) -> Result<Self, NodError> {
        let Some(loader) = &self.policy_loader else {
            return Ok(self.clone());
        };
        let policy_set = loader.load()?;
        let mut next = self.clone();
        next.policy = if policy_set.is_empty() {
            None
        } else {
            Some(Arc::new(policy_set))
        };
        next.approvals = Some(default_approval_store(
            next.policy.as_ref(),
            &next.state_dir,
        ));
        next.audit_store = Some(default_audit_store(next.policy.as_ref(), &next.state_dir));
        Ok(next)
    }

    /// Applies this governance state to an application context.
    pub fn apply(&self, ctx: AppContext) -> AppContext {
        let mut ctx = ctx
            .with_actor(self.actor.clone())
            .with_policy(self.policy.clone())
            .with_approvals(self.approvals.clone())
            .with_state_dir(self.state_dir.clone());
        if let Some(audit_store) = &self.audit_store {
            ctx = ctx.with_audit_store(audit_store.clone());
        }
        ctx
    }

    /// Builds a dependency-free operations context carrying governance only.
    pub fn operations(&self, flake_path: &Path) -> OperationsContext {
        OperationsContext::bare(flake_path)
            .with_system(Arc::new(OsSystemPort))
            .with_actor(self.actor.clone())
            .with_policy(self.policy.clone())
            .with_approvals(self.approvals.clone())
            .with_state_dir(self.state_dir.clone())
    }

    /// Builds the production graph with governance bound.
    pub fn production(
        &self,
        flake_path: &Path,
        cli_overrides: CliOverrides,
    ) -> Result<AppContext, NodError> {
        Ok(self.apply(production(flake_path, cli_overrides)?))
    }

    /// Replaces the bound actor (for example after resolving an agent token).
    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.actor = actor;
        self
    }
}

/// Builds the approval backend for a governance policy: daemon-first, with
/// the legacy shared file store only when no mandatory system policy exists.
fn default_approval_store(
    policy: Option<&Arc<PolicySet>>,
    state_dir: &Path,
) -> Arc<dyn ApprovalStorePort> {
    let has_system = policy.is_some_and(|policy| policy.has_system());
    let fallback: Option<Arc<dyn ApprovalStorePort>> = if has_system {
        None
    } else {
        Some(Arc::new(FileApprovalStore::new(state_dir)))
    };
    let client: Arc<dyn DaemonControlPort> = Arc::new(DaemonClient::from_env());
    Arc::new(DaemonApprovalStore::new(
        client,
        ResolvedDaemonTarget::Local {
            socket: local_daemon_socket(),
        },
        fallback,
    ))
}

/// Builds the audit backend for a governance policy: daemon-first, with the
/// legacy per-user JSON store only when no mandatory system policy exists.
fn default_audit_store(
    policy: Option<&Arc<PolicySet>>,
    state_dir: &Path,
) -> Arc<dyn AuditStorePort> {
    let has_system = policy.is_some_and(|policy| policy.has_system());
    let fallback: Option<Arc<dyn AuditStorePort>> = if has_system {
        None
    } else {
        Some(Arc::new(JsonAuditStore::from_env()))
    };
    let client: Arc<dyn DaemonControlPort> = Arc::new(DaemonClient::from_env());
    Arc::new(DaemonAuditStore::new(
        client,
        ResolvedDaemonTarget::Local {
            socket: local_daemon_socket(),
        },
        fallback,
        Some(state_dir.join("private").join("audit.jsonl")),
    ))
}

/// Maps an agent-token resolution failure to the public auth error contract.
pub fn map_agent_resolve_error(error: DaemonControlError) -> ApiError {
    match error {
        DaemonControlError::InvalidToken(detail) => ApiError::auth_invalid_token(detail),
        DaemonControlError::OwnerMismatch(detail) => ApiError::auth_owner_mismatch(detail),
        DaemonControlError::Unavailable(detail) => ApiError::auth_unavailable(format!(
            "cannot resolve NOD_AGENT_TOKEN via the local daemon: {detail}"
        )),
        other => ApiError::from(other),
    }
}

/// Resolves `NOD_AGENT_TOKEN` through the local daemon when it is set.
///
/// Without a token this returns the governance unchanged. With a token any
/// resolution failure is fail-closed so an invalid/revoked token or an
/// unavailable daemon cannot silently downgrade to the plain OS actor.
pub async fn resolve_agent_actor(mut governance: Governance) -> Result<Governance, ApiError> {
    if agent_token_from_env().is_none() {
        return Ok(governance);
    }
    let client = DaemonClient::from_env();
    let target = ResolvedDaemonTarget::Local {
        socket: local_daemon_socket(),
    };
    let actor = client
        .auth_resolve(&target)
        .await
        .map_err(map_agent_resolve_error)?;
    governance.actor = actor;
    Ok(governance)
}

/// Binds the reconciler ports on top of the production graph (ADR-028).
///
/// The state directory is per invocation because it comes from the resolved
/// sync options rather than from the flake; the composition root still owns
/// the concrete adapters.
pub fn with_sync(ctx: AppContext, state_dir: &Path) -> Result<AppContext, NodError> {
    Ok(ctx
        .with_git_port(Arc::new(CliGit::new()))
        .with_sync_state(Arc::new(JsonSyncStateStore::new(state_dir))))
}

/// Acquires the single-reconciler lock for `state_dir`.
pub fn sync_lock(state_dir: &Path) -> Result<SyncLock, NodError> {
    SyncLock::acquire(state_dir)
}

/// Whether a live reconciler currently holds the lock for `state_dir`.
pub fn sync_lock_held(state_dir: &Path) -> bool {
    SyncLock::held(state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::config::CliOverrides;
    use nod_domain::host::{HostEntity, SshProfile};

    #[tokio::test]
    async fn production_is_a_single_composition_root_binding_the_config_store() {
        // AC1/AC3: `production` wires the real graph and binds the config
        // store, so `resolved_profile` honours merged overrides instead of
        // falling back to the primitive `SshProfile::for_host`.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".nod.toml"),
            "[hosts.atlas]\nuser = \"philipp\"\n",
        )
        .unwrap();
        let ctx = production(dir.path(), CliOverrides::default()).unwrap();
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let profile = ctx.resolved_profile(&host).await.unwrap();
        assert_eq!(
            profile.user(),
            "philipp",
            "production must bind the store so merged overrides apply, \
             not the primitive fallback"
        );
        assert_ne!(profile, SshProfile::for_host(&host));
    }

    #[test]
    fn governance_load_from_uses_the_given_search_start() {
        let dir = tempfile::tempdir().unwrap();
        let flake = dir.path().join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        std::fs::write(
            flake.join(".nod.toml"),
            "[defaults]\npolicy = \"policy.toml\"\n",
        )
        .unwrap();
        std::fs::write(
            flake.join("policy.toml"),
            "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"deny\"\nactors = [\"*\"]\ncapabilities = [\"audit_list\"]\neffect = \"deny\"\n",
        )
        .unwrap();

        let governance = Governance::load_from(None, &flake).unwrap();
        let policy = governance.policy.expect("policy from flake config");
        assert!(policy.approvers().is_empty());
        let local = policy.local.as_ref().expect("local policy layer");
        assert_eq!(local.rules.len(), 1);
        assert_eq!(local.rules[0].id, "deny");
    }
}
