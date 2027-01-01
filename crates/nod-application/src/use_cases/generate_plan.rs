//! `GeneratePlanUseCase`: resolve closures and evaluate diffs without building
//! or activating any host (ADR-003 planning stage, ADR-071 evaluate-once).
//! No switch command or build/realize step is ever dispatched.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::build_placement::{
    group_build_candidates, resolve_target_build_candidates, BuilderOverride, TargetBuildCandidates,
};
use crate::context::AppContext;
use crate::gitops_build::plan_gitops_distributed_builds;
use crate::gitops_plan::{
    authority_epoch_for, authority_for_epoch, distribution_for, source_for,
    validate_depends_on_scope, waves_for,
};
use crate::use_cases::apply_gate::check_plan_apply_gate;
use nod_domain::closure::{ClosureRequest, DeclaredClosure};
use nod_domain::control::ScopeSummary;
use nod_domain::errors::NodError;
use nod_domain::gitops::{
    GitOpsDeclaredClosure, GitOpsExecutionKind, GitOpsPlan, GitOpsTargetPlan, GitOpsTargetStatus,
    SourceSnapshot, GITOPS_PLAN_SCHEMA_VERSION,
};
use nod_domain::host::HostEntity;
use nod_domain::plan::{DeploymentOptions, DeploymentPlan, TargetDiff, TargetPlan};

/// Builds a `DeploymentPlan` (and its diffs) while never building or
/// activating systems.
pub struct GeneratePlanUseCase {
    ctx: Arc<AppContext>,
}

impl GeneratePlanUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    /// Resolves every host's declared closure (without building) and returns
    /// a plan that has not touched any host.
    pub async fn plan(
        &self,
        hosts: Vec<HostEntity>,
        options: DeploymentOptions,
        flake_path: &Path,
    ) -> Result<DeploymentPlan, NodError> {
        self.plan_with_progress(hosts, options, flake_path, &|_, _| {})
            .await
    }

    /// Builds the plan while reporting each host's resolve and plan steps.
    pub async fn plan_with_progress(
        &self,
        hosts: Vec<HostEntity>,
        options: DeploymentOptions,
        flake_path: &Path,
        progress: &(dyn Fn(&str, &str) + Sync),
    ) -> Result<DeploymentPlan, NodError> {
        let inventory = hosts.clone();
        self.plan_with_progress_inventory(
            hosts, &inventory, None, None, options, flake_path, progress,
        )
        .await
    }

    /// Builds the plan over an explicit inventory and optional scope/source
    /// snapshot. The inventory supplies pool builders that are not selected
    /// targets; the snapshot pins the revision when the caller already
    /// resolved one (for example before approval).
    #[allow(clippy::too_many_arguments)]
    pub async fn plan_with_progress_inventory(
        &self,
        hosts: Vec<HostEntity>,
        inventory: &[HostEntity],
        scope: Option<ScopeSummary>,
        snapshot: Option<SourceSnapshot>,
        options: DeploymentOptions,
        flake_path: &Path,
        progress: &(dyn Fn(&str, &str) + Sync),
    ) -> Result<DeploymentPlan, NodError> {
        let verbose = options.verbose;
        let action = options.action.clone();
        validate_depends_on_scope(&hosts)?;
        let source_snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                self.ctx
                    .evaluator()
                    .resolve_source_snapshot(flake_path, "")
                    .await?
            }
        };
        let build_source = source_snapshot.source_path.clone();
        let requests: Vec<ClosureRequest> = hosts
            .iter()
            .map(|host| ClosureRequest::for_host(host, None))
            .collect();
        let resolved_closures = if requests.is_empty() {
            Vec::new()
        } else {
            self.ctx
                .resolve_closures(&build_source, &requests, verbose)
                .await?
        };
        let mut declarations: HashMap<String, Result<DeclaredClosure, NodError>> =
            resolved_closures
                .into_iter()
                .map(|result| (result.target, result.result))
                .collect();
        // E16: check the required apply gate after resolve_closures and before
        // any target plan/build/transfer/activation.
        let declared_for_gate: Vec<(String, String)> = hosts
            .iter()
            .map(|host| match declarations.get(&host.name) {
                Some(Ok(declared)) => (host.name.clone(), declared.drv_path.display().to_string()),
                _ => (host.name.clone(), String::new()),
            })
            .collect();
        let config_gate =
            check_plan_apply_gate(&self.ctx, flake_path, &declared_for_gate, &source_snapshot)
                .await?;
        let mut declared_by_host: HashMap<String, DeclaredClosure> = HashMap::new();
        let mut targets = Vec::with_capacity(hosts.len());
        for host in &hosts {
            progress(&host.name, "build");
            let declared = match declarations.remove(&host.name) {
                Some(result) => result?,
                None => {
                    return Err(NodError::internal(format!(
                        "resolve_closures returned no result for '{}'",
                        host.name
                    )))
                }
            };
            let current = if host.is_self {
                self.ctx.deployer_for(host).current_closure(host).await?
            } else {
                None
            };
            let depends_on = if !host.nod_config.rollout.depends_on.is_empty() {
                host.nod_config.rollout.depends_on.clone()
            } else {
                host.nod_config.depends_on.clone()
            };
            progress(&host.name, "plan");
            declared_by_host.insert(host.name.clone(), declared.clone());
            targets.push(TargetPlan {
                host_name: host.name.clone(),
                action: action.clone(),
                new_closure: Some(declared.out_path),
                current_closure: current,
                depends_on,
            });
        }

        let host_by_name: HashMap<String, HostEntity> = hosts
            .iter()
            .cloned()
            .map(|host| (host.name.clone(), host))
            .collect();
        let resolved = resolve_target_build_candidates(
            &self.ctx,
            &hosts,
            inventory,
            &BuilderOverride::None,
            &self.ctx.build_config(),
        )
        .await;
        let resolved_by_target: HashMap<String, TargetBuildCandidates> = resolved
            .into_iter()
            .map(|item| (item.target.clone(), item))
            .collect();
        let mut target_plans: Vec<GitOpsTargetPlan> = targets
            .iter()
            .map(|target| {
                let host = host_by_name.get(&target.host_name);
                let changed = target.current_closure.is_none()
                    || target.current_closure != target.new_closure;
                let pull = host
                    .and_then(|host| host.nod_config.node.as_ref())
                    .and_then(|node| node.gitops.as_ref())
                    .is_some_and(|gitops| gitops.pull.enabled);
                let execution = if pull {
                    GitOpsExecutionKind::Pull
                } else {
                    GitOpsExecutionKind::Capability
                };
                let declared = declared_by_host.get(&target.host_name);
                GitOpsTargetPlan {
                    host: target.host_name.clone(),
                    closure_attr: host.and_then(|host| host.closure_attr.clone()),
                    declared: declared.map(|declared| GitOpsDeclaredClosure {
                        drv_path: declared.drv_path.display().to_string(),
                        out_path: declared.out_path.display().to_string(),
                    }),
                    current_closure: target
                        .current_closure
                        .as_ref()
                        .map(|path| path.display().to_string()),
                    target_closure: target
                        .new_closure
                        .as_ref()
                        .map(|path| path.display().to_string()),
                    drifted: changed,
                    status: if changed {
                        GitOpsTargetStatus::Planned
                    } else {
                        GitOpsTargetStatus::Unchanged
                    },
                    detail: None,
                    execution,
                    wave: None,
                    depends_on: target.depends_on.clone(),
                    candidates: resolved_by_target
                        .get(&target.host_name)
                        .map(|resolved| resolved.candidates.clone())
                        .unwrap_or_default(),
                }
            })
            .collect();
        for target_plan in &mut target_plans {
            if let Some(resolved) = resolved_by_target.get(&target_plan.host) {
                target_plan.candidates = resolved.candidates.clone();
                if let Some(error) = &resolved.error {
                    target_plan.status = GitOpsTargetStatus::Failed;
                    target_plan.detail = Some(error.to_string());
                }
            }
        }
        let planned_names: HashSet<String> = target_plans
            .iter()
            .filter(|target| target.drifted)
            .map(|target| target.host.clone())
            .collect();
        let group_inputs: Vec<TargetBuildCandidates> = resolved_by_target
            .values()
            .filter(|resolved| planned_names.contains(&resolved.target))
            .cloned()
            .collect();
        let build_groups = group_build_candidates(&group_inputs);
        let mut waves = waves_for(&options, &hosts)?;
        waves.last_hosts = Vec::new();
        let distribution = target_plans
            .iter()
            .filter(|target| target.drifted && target.status == GitOpsTargetStatus::Planned)
            .filter_map(|target_plan| {
                let target = targets
                    .iter()
                    .find(|target| target.host_name == target_plan.host)?;
                let closure = target.new_closure.as_ref()?;
                let host = host_by_name.get(&target.host_name)?;
                let candidate = resolved_by_target
                    .get(&target.host_name)
                    .and_then(|resolved| resolved.candidates.first());
                Some(distribution_for(
                    host,
                    &closure.display().to_string(),
                    candidate,
                    self.ctx.node_config(),
                    inventory,
                    &waves.waves,
                ))
            })
            .collect();
        let wave_for_host: HashMap<String, usize> = waves
            .waves
            .iter()
            .enumerate()
            .flat_map(|(index, wave)| wave.iter().cloned().map(move |host| (host, index)))
            .collect();
        for target_plan in &mut target_plans {
            target_plan.wave = wave_for_host.get(&target_plan.host).copied();
        }
        let mut names: Vec<String> = target_plans
            .iter()
            .map(|target| target.host.clone())
            .collect();
        names.sort();
        names.dedup();
        let scope = scope.unwrap_or(ScopeSummary {
            targets: names,
            all: false,
            tag: None,
            role: None,
        });
        let gitops = self
            .ctx
            .node_config()
            .and_then(|config| config.gitops.as_ref());
        let remote = gitops
            .map(|gitops| gitops.remote.as_str())
            .unwrap_or("local");
        let branch = gitops
            .map(|gitops| gitops.branch.as_str())
            .unwrap_or("local");
        let authority_epoch =
            authority_epoch_for(&self.ctx, &source_snapshot.revision, &scope).await;
        let build_config = self
            .ctx
            .node_config()
            .and_then(|node| node.gitops.as_ref())
            .map(|gitops| gitops.build.clone())
            .unwrap_or_else(|| self.ctx.build_config());
        let distributed = plan_gitops_distributed_builds(
            &self.ctx,
            &build_config,
            inventory,
            &target_plans,
            &source_snapshot,
            &scope,
        )
        .await?;
        let gitops_plan = GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: options.action.to_str().to_string(),
            revision: source_snapshot.revision.clone(),
            source: source_for(remote, branch, &source_snapshot),
            scope,
            targets: target_plans,
            build_groups,
            distribution,
            waves,
            authority: authority_for_epoch(self.ctx.node_config(), Some(authority_epoch)),
            distributed_build: distributed.summary,
            integrations: Vec::new(),
            config_gate,
            plan_hash: String::new(),
        }
        .with_hash();
        Ok(DeploymentPlan {
            targets,
            options,
            gitops_plan: Some(gitops_plan),
        })
    }

    /// Computes the diff view for a plan (preview). Targets without a staged
    /// closure are omitted from the diff records.
    pub fn diffs(&self, plan: DeploymentPlan) -> Vec<TargetDiff> {
        let mut out = Vec::<TargetDiff>::with_capacity(plan.targets.len());
        for target in plan.targets {
            if target.new_closure.is_none() {
                continue;
            }
            let current = target
                .current_closure
                .clone()
                .unwrap_or(PathBuf::from("/unknown"));
            let new_path = target.new_closure.clone().unwrap_or(PathBuf::from(""));
            out.push(TargetDiff {
                host_name: target.host_name,
                current_closure: target.current_closure.clone(),
                new_closure: new_path.clone(),
                changed: target.current_closure.is_none() || current != new_path,
            });
        }
        out
    }
}
