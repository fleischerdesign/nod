//! Typed application operations: the single implementation behind CLI, MCP
//! and daemon control adapters.
//!
//! Each catalog capability has one typed input, one typed output and one async
//! function. Operations compose existing use cases and ports; they never
//! import concrete infrastructure adapters.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::selection::{
    resolve_targets, DefaultScope, TargetAxes, TargetRequirement, TargetSelection,
};
use crate::domain::errors::NodError;
use crate::domain::host::HostEntity;
use crate::domain::ports::daemon_control::DaemonControlPort;
use crate::domain::watch::SyncOptions;

pub mod audit;
pub mod capabilities;
pub mod daemon;
pub mod dispatch;
pub mod fleet;
pub mod inputs;
pub mod provider;
pub mod sync;

pub use crate::application::catalog::validate_scope;
pub use inputs::{DaemonTarget, FleetAction, SyncRunInput, TargetScope};

/// Shared context passed to every operation.
#[derive(Clone)]
pub struct OperationsContext {
    app: Option<Arc<AppContext>>,
    flake_path: PathBuf,
    verbose: bool,
    daemon: Option<Arc<dyn DaemonControlPort>>,
    sync_defaults: SyncOptions,
    provider_config: Option<PathBuf>,
    provider_state_dir: PathBuf,
}

impl OperationsContext {
    /// Builds a context over a seeded application context and flake root.
    pub fn new(app: Arc<AppContext>, flake_path: impl Into<PathBuf>) -> Self {
        Self {
            app: Some(app),
            flake_path: flake_path.into(),
            verbose: false,
            daemon: None,
            sync_defaults: SyncOptions::default(),
            provider_config: None,
            provider_state_dir: PathBuf::from("/var/lib/nod"),
        }
    }

    /// Builds a context with no application bindings (for catalog-only calls).
    pub fn bare(flake_path: impl Into<PathBuf>) -> Self {
        Self {
            app: None,
            flake_path: flake_path.into(),
            verbose: false,
            daemon: None,
            sync_defaults: SyncOptions::default(),
            provider_config: None,
            provider_state_dir: PathBuf::from("/var/lib/nod"),
        }
    }

    /// Resolves the application context or reports it is unbound.
    pub fn app(&self) -> Result<Arc<AppContext>, ApiError> {
        self.app
            .clone()
            .ok_or_else(|| ApiError::config("no application context is bound"))
    }

    /// The application context when bound.
    pub fn app_opt(&self) -> Option<Arc<AppContext>> {
        self.app.clone()
    }

    /// Flake root this operation works on.
    pub fn flake_path(&self) -> &Path {
        &self.flake_path
    }

    /// Whether verbose diagnostics are requested.
    pub fn verbose(&self) -> bool {
        self.verbose
    }

    /// Sets verbose mode.
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    /// Binds a daemon control client.
    pub fn with_daemon(mut self, daemon: Arc<dyn DaemonControlPort>) -> Self {
        self.daemon = Some(daemon);
        self
    }

    /// Resolves the daemon control client or reports it is unavailable.
    pub fn daemon(&self) -> Result<Arc<dyn DaemonControlPort>, ApiError> {
        self.daemon
            .clone()
            .ok_or_else(|| ApiError::daemon_unavailable("no daemon control client is bound"))
    }

    /// Sets the default sync options used by sync operations.
    pub fn with_sync_defaults(mut self, defaults: SyncOptions) -> Self {
        self.sync_defaults = defaults;
        self
    }

    /// The default sync options.
    pub fn sync_defaults(&self) -> &SyncOptions {
        &self.sync_defaults
    }

    /// Overrides the provider configuration file path.
    pub fn with_provider_config(mut self, config: Option<PathBuf>) -> Self {
        self.provider_config = config;
        self
    }

    /// The provider configuration file path, when one was given.
    pub fn provider_config(&self) -> Option<&Path> {
        self.provider_config.as_deref()
    }

    /// Sets the provider state directory.
    pub fn with_provider_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.provider_state_dir = state_dir;
        self
    }

    /// The provider state directory.
    pub fn provider_state_dir(&self) -> &Path {
        &self.provider_state_dir
    }
}

/// The local machine's hostname, used by the shared selector.
pub(crate) fn local_hostname() -> String {
    hostname::get()
        .map(|host| host.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Discovers hosts from the operation context's flake.
pub(crate) async fn discover_hosts(ctx: &OperationsContext) -> Result<Vec<HostEntity>, ApiError> {
    let app = ctx.app()?;
    let hosts = app
        .evaluator()
        .discover_hosts_degraded(ctx.flake_path(), ctx.verbose())
        .await?;
    Ok(hosts)
}

/// Selects hosts using the shared selector semantics.
pub(crate) fn select_hosts(
    hosts: Vec<HostEntity>,
    scope: &TargetScope,
    default_scope: DefaultScope,
    requirement: TargetRequirement,
) -> Vec<HostEntity> {
    let hostname = local_hostname();
    resolve_targets(
        hosts,
        &hostname,
        TargetAxes {
            target: scope.target.as_deref(),
            tag: scope.tag.as_deref(),
            role: scope.role.as_deref(),
            all: scope.all,
            scope: default_scope,
        },
        requirement,
    )
}

/// Builds the typed unmatched-selection error for a scope.
pub(crate) fn unmatched_scope_error(scope: &TargetScope) -> ApiError {
    let target = scope.target.as_deref().unwrap_or("local");
    match TargetSelection::unmatched(target, scope.tag.as_deref(), scope.role.as_deref()) {
        NodError::Config { detail } => ApiError::scope_unknown_host(detail),
        other => ApiError::scope_unknown_host(other.to_string()),
    }
}

/// Requires a non-empty selection.
pub(crate) fn require_selected(
    selected: Vec<HostEntity>,
    scope: &TargetScope,
) -> Result<Vec<HostEntity>, ApiError> {
    if selected.is_empty() {
        Err(unmatched_scope_error(scope))
    } else {
        Ok(selected)
    }
}

/// Applies the config store's merged overrides to each host.
pub(crate) async fn apply_config_to_hosts(
    ctx: &OperationsContext,
    hosts: Vec<HostEntity>,
) -> Result<Vec<HostEntity>, ApiError> {
    let store = ctx.app()?.config_store()?;
    let mut staged = Vec::with_capacity(hosts.len());
    for host in hosts {
        staged.push(store.apply_to(host).await?);
    }
    Ok(staged)
}
