//! Integration declaration and state ports used by the integration operations.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::desired::{Desired, DesiredSource};
use crate::errors::NodError;
use crate::integration_revision::IntegrationRevisionHistory;
use crate::ownership::Ownership;
use crate::policy::Policy;
use crate::ports::sync_lock::LockGuard;
use crate::provider::{
    ApplyResponse, Change, DesiredResource, Handshake, IntegrationFailurePolicy, IntegrationOrder,
    ObserveResponse, ObservedResource, PlanResponse, RollbackPlan,
};

/// One integration resolved from the fleet declaration.
#[derive(Debug, Clone)]
pub struct IntegrationDeclaration {
    /// Integration name (the declaration key).
    pub name: String,
    /// Provider adapter executable.
    pub command: PathBuf,
    /// Settings passed to the provider (empty object by default).
    pub settings: serde_json::Value,
    /// Declared desired state, when any.
    pub desired: Option<DesiredSource>,
    /// Whether the daemon may apply changes.
    pub apply: bool,
    /// Daemon cadence in seconds.
    pub interval_secs: u64,
    /// Per-operation timeout in seconds.
    pub timeout_secs: u64,
    /// Ordering relative to host sweeps.
    pub order: IntegrationOrder,
    /// Environment variable names forwarded to the provider adapter.
    pub env: Vec<String>,
    /// Files declaring KEY=VALUE lines for the allowlisted environment names.
    pub env_files: Vec<PathBuf>,
    /// Deletion policy declared for this integration.
    pub policy: Policy,
    /// Other integrations this integration depends on.
    pub depends_on: Vec<String>,
    /// What a rollout-coupled failure does to the rollout.
    pub failure_policy: IntegrationFailurePolicy,
    /// Explicit host placement; `None` schedules on every host.
    pub runs_on: Option<String>,
}

impl IntegrationDeclaration {
    /// Settings with the empty-object default applied.
    pub fn settings_or_empty(&self) -> serde_json::Value {
        if self.settings.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            self.settings.clone()
        }
    }
}

/// Loads integration declarations from the flake output or `.nod.toml`.
#[async_trait]
pub trait IntegrationDeclarationPort: Send + Sync {
    /// Loads all declared integrations in deterministic name order.
    async fn declarations(
        &self,
        flake_path: &Path,
        config: Option<&Path>,
    ) -> Result<Vec<IntegrationDeclaration>, NodError>;

    /// Resolves an inline or file-backed desired-state source.
    fn resolve_desired(&self, source: &DesiredSource) -> Result<Desired, NodError>;
}

/// Persists integration ownership records, rollback plans and locks.
pub trait IntegrationStatePort: Send + Sync {
    /// Loads the ownership record for `integration`, defaulting when absent.
    fn load_ownership(&self, state_dir: &Path, integration: &str) -> Result<Ownership, NodError>;

    /// Saves the ownership record.
    fn save_ownership(&self, state_dir: &Path, record: &Ownership) -> Result<(), NodError>;

    /// Saves the rollback plan for an integration.
    fn save_plan(&self, state_dir: &Path, plan: &RollbackPlan) -> Result<(), NodError>;

    /// Loads the recorded rollback plan, when present.
    fn load_plan(
        &self,
        state_dir: &Path,
        integration: &str,
    ) -> Result<Option<RollbackPlan>, NodError>;

    /// Removes the recorded rollback plan.
    fn clear_plan(&self, state_dir: &Path, integration: &str) -> Result<(), NodError>;

    /// Loads the verified declaration history, when present.
    fn load_revisions(
        &self,
        state_dir: &Path,
        integration: &str,
    ) -> Result<Option<IntegrationRevisionHistory>, NodError>;

    /// Saves the verified declaration history atomically.
    fn save_revisions(
        &self,
        state_dir: &Path,
        history: &IntegrationRevisionHistory,
    ) -> Result<(), NodError>;

    /// Acquires the per-integration reconciliation lock.
    fn acquire_lock(&self, state_dir: &Path, integration: &str) -> Result<LockGuard, NodError>;
}

/// One open provider protocol session.
///
/// The provider runtime adapter starts the provider process, performs the
/// handshake and exposes the provider conversation through this port.
#[async_trait]
pub trait ProviderSessionPort: Send {
    /// Handshake returned by the provider when the session opened.
    fn handshake(&self) -> &Handshake;

    /// Observes the provider's world.
    async fn observe(&mut self, settings: &serde_json::Value) -> Result<ObserveResponse, NodError>;

    /// Asks the provider for a plan.
    async fn plan(
        &mut self,
        settings: &serde_json::Value,
        desired: &[DesiredResource],
        observed: &[ObservedResource],
    ) -> Result<PlanResponse, NodError>;

    /// Applies exactly the approved changes.
    async fn apply(
        &mut self,
        settings: &serde_json::Value,
        changes: &[Change],
    ) -> Result<ApplyResponse, NodError>;

    /// Invokes any optional operation advertised in the handshake.
    ///
    /// `arguments` is a JSON object merged into the request frame alongside
    /// `op` and `config`; the provider decides the operation's argument shape.
    async fn invoke_operation(
        &mut self,
        operation: &str,
        settings: &serde_json::Value,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, NodError>;
}

/// Opens provider sessions for reconcile/adopt/rollback use cases.
#[async_trait]
pub trait ProviderFactoryPort: Send + Sync {
    /// Starts `command`, loads `env_files`, resolves the allowlisted `env`
    /// names, performs the handshake and returns the open session.
    async fn open(
        &self,
        command: &Path,
        timeout: std::time::Duration,
        env: &[String],
        env_files: &[PathBuf],
    ) -> Result<Box<dyn ProviderSessionPort>, NodError>;
}
