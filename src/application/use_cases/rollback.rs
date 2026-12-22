//! `RollbackUseCase`: revert a host to its previous known-good generation
//! profile by dispatching to the resolved `DeployerPort::rollback` (ADR-003).

use std::sync::Arc;
use std::time::Instant;

use crate::application::concurrency::elapsed_ms;
use crate::application::context::AppContext;
use crate::domain::deployment::{DeploymentState, HostOutcomeDto};
use crate::domain::errors::NodError;
use crate::domain::event::{Event, RunId};
use crate::domain::host::HostEntity;
use crate::domain::plan::DeploymentAction;

/// Executes a single-host rollback.
pub struct RollbackUseCase {
    ctx: Arc<AppContext>,
}

impl RollbackUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    /// Rolls `host` back through the deployer its target resolved to.
    pub async fn execute(&self, host: &HostEntity) -> Result<(), NodError> {
        self.execute_with_run_id(host, RunId::generate()).await
    }

    /// Rolls `host` back with an explicit run identifier for correlated events.
    pub async fn execute_with_run_id(
        &self,
        host: &HostEntity,
        run_id: RunId,
    ) -> Result<(), NodError> {
        let sink = self.ctx.event_sink();
        if let Some(sink) = &sink {
            sink.emit(Event::DeploymentStarted {
                run_id: run_id.clone(),
                action: DeploymentAction::Rollback,
                dry_run: false,
                hosts: vec![host.name.clone()],
            });
            sink.emit(Event::HostStateChanged {
                run_id: run_id.clone(),
                host: host.name.clone(),
                state: DeploymentState::RollbackTriggered,
            });
        }

        let started = Instant::now();
        let result = async {
            let deployer = self.ctx.deployer_for(host);
            let profile = self.ctx.resolved_profile(host).await?;
            deployer.rollback(host, &profile).await
        }
        .await;
        let duration_ms = elapsed_ms(started);

        match result {
            Ok(()) => {
                let outcome = HostOutcomeDto {
                    host: host.name.clone(),
                    state: DeploymentState::RolledBack,
                    ok: true,
                    rolled_back: true,
                    failure: None,
                    health_verified: None,
                    health_verdict: None,
                    duration_ms: Some(duration_ms),
                };
                if let Some(sink) = &sink {
                    sink.emit(Event::HostStateChanged {
                        run_id: run_id.clone(),
                        host: host.name.clone(),
                        state: DeploymentState::RolledBack,
                    });
                    sink.emit(Event::DeploymentFinished {
                        run_id,
                        aborted: false,
                        outcomes: vec![outcome],
                        duration_ms: Some(duration_ms),
                    });
                }
                Ok(())
            }
            Err(error) => {
                let outcome = HostOutcomeDto {
                    host: host.name.clone(),
                    state: DeploymentState::Failed,
                    ok: false,
                    rolled_back: false,
                    failure: Some(error.to_string()),
                    health_verified: None,
                    health_verdict: None,
                    duration_ms: Some(duration_ms),
                };
                if let Some(sink) = &sink {
                    sink.emit(Event::HostStateChanged {
                        run_id: run_id.clone(),
                        host: host.name.clone(),
                        state: DeploymentState::Failed,
                    });
                    sink.emit(Event::DeploymentFinished {
                        run_id,
                        aborted: false,
                        outcomes: vec![outcome],
                        duration_ms: Some(duration_ms),
                    });
                }
                Err(error)
            }
        }
    }
}
