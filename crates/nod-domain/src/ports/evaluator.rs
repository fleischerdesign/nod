//! Evaluator port: Nix host discovery, closure resolution and realization.
//!
//! Resolution and realization are separate operations (ADR-071): resolution
//! evaluates what the flake declares without building it, realization makes
//! the declared derivations present in the local store. Inspection uses the
//! former, deployment the latter.

use async_trait::async_trait;
use std::path::{Path, PathBuf};

use crate::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
use crate::errors::NodError;
use crate::gitops::SourceSnapshot;
use crate::host::{BuilderHost, HostEntity};

/// Discovers `nixosConfigurations` hosts and builds toplevel closures.
#[async_trait]
pub trait EvaluatorPort: Send + Sync {
    /// Discovers all hosts declared in the flake's `nixosConfigurations`.
    async fn discover_hosts(
        &self,
        flake_path: &Path,
        verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError>;

    /// Strict discovery (P7a): any per-host metadata `nix eval`/parse failure
    /// is a hard error carrying the failing host's name. Used by targeted
    /// single-host paths so an operator is never silently disconnected from
    /// the one host they meant to touch.
    ///
    /// Provided default delegates to [`Self::discover_hosts`], so non-Nix
    /// evaluators (test mocks) inherit strict behavior without implementing
    /// this method.
    async fn discover_hosts_strict(
        &self,
        flake_path: &Path,
        verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        self.discover_hosts(flake_path, verbose).await
    }

    /// Degraded discovery (P7a): a failing host's metadata eval is skipped
    /// and reported via a warning, and the host is omitted from the result;
    /// the rest of the fleet is still discovered. Only a whole-matrix `nix
    /// eval` failure is hard. Used by fleet/all/status paths.
    ///
    /// Provided default delegates to [`Self::discover_hosts`], so non-Nix
    /// evaluators (test mocks) keep working without implementing this method.
    async fn discover_hosts_degraded(
        &self,
        flake_path: &Path,
        verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        self.discover_hosts(flake_path, verbose).await
    }

    /// Builds the closure a target declares, returning its store path.
    ///
    /// `closure_attr` is what discovery resolved for the target
    /// (`HostEntity::closure_attr`). `None` means the target declares no closure at
    /// all - selection skips those targets before they reach a builder, so seeing
    /// `None` here is a programming error made audible instead of a failed build.
    async fn build_toplevel<'a>(
        &self,
        flake_path: &Path,
        host_name: &str,
        closure_attr: Option<String>,
        builder: Option<&'a BuilderHost>,
        verbose: bool,
    ) -> Result<PathBuf, NodError>;

    /// Evaluates the closures a batch of targets declares, without building
    /// them (ADR-071).
    ///
    /// One entry is returned per request, in request order. Only failures
    /// that belong to no single target (an unusable flake, an unlaunchable
    /// Nix) are returned as the outer error; a per-target evaluation failure
    /// belongs in that target's result.
    ///
    /// The provided default is an error rather than a build fallback: a test
    /// adapter that cannot resolve must not silently build, or the production
    /// promise that inspection never builds would be untestable.
    async fn resolve_closures(
        &self,
        flake_path: &Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
        let _ = (flake_path, requests, verbose);
        Err(NodError::internal(
            "resolve_closures not implemented for this evaluator",
        ))
    }

    /// Realizes a batch of closures into the local store (ADR-071).
    ///
    /// A request that carries a [`ClosureRequest::declared`] closure is
    /// realized from its derivation; one that does not is resolved first.
    /// `builder` names the remote builder for the whole batch, so callers
    /// group requests by placement before calling this.
    ///
    /// The provided default fans out to [`Self::build_toplevel`] so existing
    /// test adapters keep working; the Nix adapter overrides it with one
    /// batched realization. Like resolution, it returns one entry per request
    /// in request order.
    async fn realize_closures<'a>(
        &self,
        flake_path: &Path,
        requests: &[ClosureRequest],
        builder: Option<&'a BuilderHost>,
        verbose: bool,
    ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
        let mut results = Vec::with_capacity(requests.len());
        for request in requests {
            let result = self
                .build_toplevel(
                    flake_path,
                    &request.target,
                    request.closure_attr.clone(),
                    builder,
                    verbose,
                )
                .await
                .map(|path| RealizedClosure::local(request.target.clone(), path));
            results.push(TargetResult {
                target: request.target.clone(),
                result,
            });
        }
        Ok(results)
    }

    /// Resolves the immutable source snapshot for one rollout: revision plus
    /// pinned store path/digest from flake metadata, falling back to the
    /// checkout path. Test evaluators inherit the checkout fallback.
    async fn resolve_source_snapshot(
        &self,
        flake_path: &Path,
        fallback_revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        Ok(SourceSnapshot::checkout(fallback_revision, flake_path))
    }

    /// Resolves the immutable source snapshot for a historical Git revision.
    ///
    /// `SyncReconcilerUseCase` rollback calls this with the previous verified
    /// revision so the same pinned rollout graph can be built from that
    /// commit without moving the checkout. Test evaluators inherit the
    /// existing snapshot hook with the target as fallback revision; the Nix
    /// adapter overrides it to evaluate the repository at `revision`.
    async fn resolve_source_snapshot_at_revision(
        &self,
        flake_path: &Path,
        revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        self.resolve_source_snapshot(flake_path, revision).await
    }

    /// Evaluates a Nix attribute expression in the context of a host configuration (ADR-016).
    async fn eval_expr(
        &self,
        flake_path: &Path,
        host_name: &str,
        expr: &str,
        json: bool,
    ) -> Result<String, NodError> {
        let _ = (flake_path, host_name, expr, json);
        Err(NodError::internal(
            "eval_expr not implemented for this evaluator",
        ))
    }
}
