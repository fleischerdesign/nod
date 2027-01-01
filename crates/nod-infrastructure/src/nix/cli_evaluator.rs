//! Nix CLI evaluator adapter: host discovery and closure building.

use async_trait::async_trait;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use nod_domain::capability::NodeCapabilityId;
use nod_domain::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
use nod_domain::config::NodConfig;
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::host::{validate_role_labels, BuilderHost, HostEntity};
use nod_domain::identity::NodeId;
use nod_domain::ports::evaluator::EvaluatorPort;
use serde::Deserialize;

/// One entry of `nix build --dry-run --json` (ADR-071).
#[derive(Debug, Deserialize)]
struct BuildJsonEntry {
    #[serde(rename = "drvPath")]
    drv_path: String,
    outputs: BTreeMap<String, String>,
}

/// Parsed per-host flake metadata (`config.nod`) with graceful fallbacks
/// (ADR-004 tier 3). JSON keys are camelCase via serde renaming; the nested
/// `nod` object carries the whole module surface (build / rollout /
/// health / hooks) and is materialized onto the `HostEntity`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FlakeMeta {
    #[serde(default)]
    peer_endpoint: String,
    #[serde(default)]
    node_id: Option<NodeId>,
    #[serde(default)]
    expected_capabilities: Vec<NodeCapabilityId>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// The flake attribute this target's closure is built from; absent/null when the
    /// target declares no closure at all (`HostEntity::closure_attr`).
    #[serde(default)]
    closure_attr: Option<String>,
    /// The raw `config.nod` object; `null` when the host does not use the
    /// nod module.
    #[serde(default)]
    nod: Option<NodConfig>,
}

/// Evaluates the flake via the Nix CLI to discover hosts and build closures.
pub struct NixCliEvaluator;

impl NixCliEvaluator {
    pub fn new() -> Self {
        Self
    }

    /// Resolves the current checkout snapshot with read-only lock flags.
    pub async fn resolve_source_snapshot_read_only(
        &self,
        flake_path: &Path,
        fallback_revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        let canonical = match Self::canonical_flake(flake_path) {
            Ok(path) => path,
            Err(_) => {
                let fallback = Self::source_fallback_revision(None, fallback_revision, flake_path);
                return Ok(SourceSnapshot::checkout(fallback, flake_path));
            }
        };
        let reference = canonical.to_string_lossy().into_owned();
        self.resolve_flake_reference_with_lock_mode(
            &reference,
            &canonical,
            fallback_revision,
            flake_path,
            false,
            true,
        )
        .await
    }

    /// Resolves a historical revision snapshot with read-only lock flags.
    pub async fn resolve_source_snapshot_at_revision_read_only(
        &self,
        flake_path: &Path,
        revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        let canonical = Self::canonical_flake(flake_path)?;
        let reference = format!("git+file://{}?rev={revision}", canonical.display());
        self.resolve_flake_reference_with_lock_mode(
            &reference, &canonical, revision, flake_path, true, true,
        )
        .await
    }
}

impl Default for NixCliEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

impl NixCliEvaluator {
    fn create_braille_spinner(msg: &str) -> ProgressBar {
        let pb = ProgressBar::new_spinner();
        pb.set_style(
            ProgressStyle::default_spinner()
                .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
                .template("  {spinner:.cyan} {msg}")
                .unwrap(),
        );
        pb.set_message(msg.to_string());
        pb.enable_steady_tick(Duration::from_millis(80));
        pb
    }

    /// Escapes a value for interpolation into a double-quoted Nix string
    /// literal (AC4): `\`, `"` and the `${` interpolation marker are escaped
    /// so host names / flake paths with special characters evaluate literally
    /// (spaces need no escaping inside a Nix string).
    fn nix_escape(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut chars = value.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '$' if chars.peek() == Some(&'{') => {
                    out.push_str("\\${");
                    chars.next(); // consume the '{'
                }
                _ => out.push(c),
            }
        }
        out
    }

    /// Resolves the flake root to an absolute path for downstream Nix
    /// expressions (`import "<abs>"`, `#nixosConfigurations`). A bare
    /// relative path such as `.` would otherwise embed as `import "."`,
    /// which Lix rejects with "string '.' doesn't represent an absolute
    /// path". Errors when the path cannot be canonicalized (missing root).
    fn canonical_flake(flake_path: &Path) -> Result<PathBuf, NodError> {
        std::fs::canonicalize(flake_path).map_err(|e| NodError::Config {
            detail: format!(
                "cannot resolve flake path '{}': {}",
                flake_path.display(),
                e
            ),
        })
    }

    /// Builds the `--apply` lambda that extracts the `config.nod` surface
    /// (AC4, tier 3) from a host's evaluated config. The host name is escaped
    /// so names containing quotes or `${` evaluate literally. It reads a
    /// single `x` argument (the evaluated config) and returns the same field
    /// set node's `NixCliEvaluator::collect_hosts` deserializes.
    ///
    /// No `import` is emitted: the host config is reached via a flake
    /// reference (`<path>#nixosConfigurations.<name>.config`), which is
    /// pure-mode-safe and works for flakes without a `default.nix`.
    fn build_meta_expr(flake_path: &Path, name: &str) -> String {
        let _ = flake_path;
        let name = Self::nix_escape(name);
        format!(
            "x: let n = if x ? nod then x.nod else {{}}; node = if n ? node then n.node else {{}}; roleLists = (if n ? roles && builtins.isList n.roles then map toString n.roles else []) ++ (if node ? roles && builtins.isList node.roles then map toString node.roles else []); roles = roleLists; in {{ peerEndpoint = if n ? peerEndpoint then n.peerEndpoint else (if x ? networking && x.networking ? hostName then x.networking.hostName else \"{name}\"); nodeId = if n ? nodeId then n.nodeId else null; expectedCapabilities = if n ? expectedCapabilities && builtins.isList n.expectedCapabilities then map toString n.expectedCapabilities else []; roles = roles; tags = if n ? tags && builtins.isList n.tags then map toString n.tags else []; nod = if x ? nod && x.nod ? build then x.nod else null; }}",
        )
    }

    /// Runs one per-host `nix eval` and parses its JSON into `FlakeMeta`,
    /// propagating spawn, non-zero exit and parse failures as typed errors
    /// keyed on the host name (AC4) instead of silently defaulting to
    /// `FlakeMeta::default()`.
    fn eval_meta(
        name: &str,
        output: Result<Output, std::io::Error>,
    ) -> Result<FlakeMeta, NodError> {
        let output = output.map_err(|_| {
            NodError::evaluation(format!(
                "failed to evaluate flake metadata for host '{name}': could not launch `nix eval`"
            ))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(NodError::evaluation(format!(
                "failed to evaluate flake metadata for host '{name}': {}",
                stderr.trim()
            )));
        }
        serde_json::from_slice::<FlakeMeta>(&output.stdout)
            .map_err(|_| NodError::parse_failure(format!("flake metadata JSON for host '{name}'")))
    }

    /// Runs one host's `nix eval` subprocess for its `config.nod` metadata and
    /// maps the outcome through [`Self::eval_meta`]. The subprocess launch is
    /// kept here (async) so the pure [`Self::collect_hosts`] fold stays
    /// unit-testable without a Nix toolchain.
    ///
    /// The host config is reached via a flake reference
    /// (`<abs-path>#nixosConfigurations.<name>.config`) with an `--apply`
    /// field-extraction lambda — pure-mode-safe and correct for flakes that
    /// have no `default.nix` (an `import "<path>"` approach fails on both
    /// counts).
    async fn eval_host_meta(flake_path: &Path, name: &str) -> Result<FlakeMeta, NodError> {
        let lambda = Self::build_meta_expr(flake_path, name);
        let flake_ref = format!(
            "{}#nixosConfigurations.{}.config",
            flake_path.display(),
            name
        );
        let args = Self::meta_eval_args(&flake_ref, &lambda);
        let meta_output = Command::new("nix").args(&args).output().await;
        Self::eval_meta(name, meta_output).map(|mut meta| {
            // The per-host path knows what it evaluated: a host of
            // `nixosConfigurations` has a toplevel by construction, so the attribute
            // needs no probe here.
            meta.closure_attr = Some(format!(
                "#nixosConfigurations.{name}.config.system.build.toplevel"
            ));
            meta
        })
    }

    /// Builds the `nix eval` argv for one host's metadata: evaluate the flake
    /// reference and map it through the `--apply` field-extraction lambda.
    /// Pure and side-effect free so the command shape is unit-testable
    /// without a Nix toolchain.
    fn meta_eval_args(flake_ref: &str, lambda: &str) -> Vec<String> {
        vec![
            "eval".to_string(),
            "--json".to_string(),
            "--apply".to_string(),
            lambda.to_string(),
            flake_ref.to_string(),
        ]
    }

    /// Pure per-host fold: converts each per-host metadata result into a
    /// `HostEntity`, carrying any per-host eval/parse failure as
    /// `Err((name, error))` so the caller decides whether to hard-fail
    /// (strict) or skip-and-report (degraded). No subprocesses here, so the
    /// entities and the failure pairing are unit-testable in isolation.
    fn collect_hosts(
        meta_results: Vec<(String, Result<FlakeMeta, NodError>)>,
    ) -> Vec<Result<HostEntity, (String, NodError)>> {
        let local_hostname = hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_default();
        meta_results
            .into_iter()
            .map(|(name, meta)| match meta {
                Ok(meta) => {
                    let mut entity =
                        HostEntity::new(&name, &meta.peer_endpoint, name == local_hostname);
                    entity.node_id = meta.node_id;
                    entity.expected_capabilities = meta.expected_capabilities.clone();
                    entity.tags = meta.tags.clone();
                    let mut roles = meta.roles.clone();
                    if let Some(nod) = &meta.nod {
                        roles.extend(nod.roles.clone());
                        if let Some(node) = &nod.node {
                            roles.extend(node.roles.clone());
                        }
                    }
                    entity.roles =
                        validate_role_labels(&roles).map_err(|error| (name.clone(), error))?;
                    entity.closure_attr = meta.closure_attr.clone();
                    if let Some(nod) = meta.nod {
                        entity.nod_config = nod;
                    }
                    Ok(entity)
                }
                Err(e) => Err((name, e)),
            })
            .collect()
    }

    /// Builds the operator-facing warning for a skipped host, naming the host
    /// so the operator knows which fleet member was silently omitted (AC6).
    fn skip_warning(name: &str, err: &NodError) -> String {
        format!("warning: skipping host '{name}': {err}")
    }

    /// Resolves the per-host results into discovered hosts. In degraded mode a
    /// failing host is skipped with a warning naming it; in strict mode any
    /// failure is propagated as a hard error (which already carries the host
    /// name from [`Self::eval_meta`]).
    fn resolve_hosts(
        results: Vec<Result<HostEntity, (String, NodError)>>,
        degraded: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        let mut hosts = Vec::with_capacity(results.len());
        for res in results {
            match res {
                Ok(host) => hosts.push(host),
                Err((name, e)) if degraded => {
                    eprintln!("{}", Self::skip_warning(&name, &e));
                }
                Err((_, e)) => return Err(e),
            }
        }
        Ok(hosts)
    }

    /// Builds the single-batch `--apply` lambda that extracts the metadata for
    /// Builds the single-batch `--apply` lambda that extracts the metadata for
    /// all host configurations in one `nix eval` invocation.
    fn build_batch_meta_expr() -> &'static str {
        "configs: builtins.mapAttrs (name: host: let x = host.config; n = if x ? nod then x.nod else {}; node = if n ? node then n.node else {}; roleLists = (if n ? roles && builtins.isList n.roles then map toString n.roles else []) ++ (if node ? roles && builtins.isList node.roles then map toString node.roles else []); roles = roleLists; in { peerEndpoint = if n ? peerEndpoint then n.peerEndpoint else (if x ? networking && x.networking ? hostName then x.networking.hostName else name); nodeId = if n ? nodeId then n.nodeId else null; expectedCapabilities = if n ? expectedCapabilities && builtins.isList n.expectedCapabilities then map toString n.expectedCapabilities else []; roles = roles; tags = if n ? tags && builtins.isList n.tags then map toString n.tags else []; closureAttr = \"#nixosConfigurations.${name}.config.system.build.toplevel\"; nod = if x ? nod && x.nod ? build then x.nod else null; }) configs"
    }

    fn build_batch_nod_targets_expr() -> &'static str {
        "targets: builtins.mapAttrs (name: t: let isDrv = builtins.isAttrs t && t ? type && t.type == \"derivation\"; meta = if isDrv then {} else t; n = if meta ? nod then meta.nod else {}; node = if n ? node then n.node else {}; roleLists = (if meta ? roles && builtins.isList meta.roles then map toString meta.roles else []) ++ (if n ? roles && builtins.isList n.roles then map toString n.roles else []) ++ (if node ? roles && builtins.isList node.roles then map toString node.roles else []); roles = roleLists; in { peerEndpoint = if meta ? peerEndpoint then meta.peerEndpoint else if n ? peerEndpoint then n.peerEndpoint else \"127.0.0.1\"; nodeId = if n ? nodeId then n.nodeId else null; expectedCapabilities = if n ? expectedCapabilities && builtins.isList n.expectedCapabilities then map toString n.expectedCapabilities else []; roles = roles; tags = if meta ? tags && builtins.isList meta.tags then map toString meta.tags else []; closureAttr = if isDrv then \"#nodTargets.${name}\" else if meta ? package then \"#nodTargets.${name}.package\" else null; nod = if meta ? nod && meta.nod ? build then meta.nod else null; }) (if builtins.isAttrs targets then targets else {})"
    }

    /// Evaluates all host metadata across the fleet. First attempts a single-batch
    /// evaluation via `builtins.mapAttrs`. If batch evaluation fails, automatically
    /// falls back to per-host evaluation. Also merges universal `nodTargets` (ADR-026).
    async fn eval_host_metas(
        &self,
        flake_path: &Path,
    ) -> Result<Vec<(String, Result<FlakeMeta, NodError>)>, NodError> {
        let canonical_flake = Self::canonical_flake(flake_path)?;
        let pb = Self::create_braille_spinner("Evaluating host matrix...");
        let lambda = Self::build_batch_meta_expr();
        let output = Command::new("nix")
            .args([
                "eval",
                "--json",
                &format!("{}#nixosConfigurations", canonical_flake.display()),
                "--apply",
                lambda,
            ])
            .output()
            .await;

        pb.finish_and_clear();

        let mut all_results = Vec::new();

        if let Ok(output) = output {
            if output.status.success() {
                if let Ok(parsed) = serde_json::from_slice::<
                    std::collections::BTreeMap<String, FlakeMeta>,
                >(&output.stdout)
                {
                    all_results.extend(parsed.into_iter().map(|(name, meta)| (name, Ok(meta))));
                }
            }
        }

        if all_results.is_empty() {
            // Fallback to per-host evaluation if batch evaluation failed
            if let Ok(per_host) = self.eval_per_host_metas(&canonical_flake).await {
                all_results = per_host;
            }
        }

        // Query universal nodTargets if present in the flake (ADR-026)
        let targets_lambda = Self::build_batch_nod_targets_expr();
        let targets_output = Command::new("nix")
            .args([
                "eval",
                "--json",
                &format!("{}#nodTargets", canonical_flake.display()),
                "--apply",
                targets_lambda,
            ])
            .output()
            .await;

        if let Ok(output) = targets_output {
            if output.status.success() {
                if let Ok(parsed) = serde_json::from_slice::<
                    std::collections::BTreeMap<String, FlakeMeta>,
                >(&output.stdout)
                {
                    all_results.extend(parsed.into_iter().map(|(name, meta)| (name, Ok(meta))));
                }
            }
        }

        Ok(all_results)
    }

    /// Fallback per-host evaluator: lists host names and evaluates each host individually in parallel.
    async fn eval_per_host_metas(
        &self,
        flake_path: &Path,
    ) -> Result<Vec<(String, Result<FlakeMeta, NodError>)>, NodError> {
        let pb = Self::create_braille_spinner("Evaluating host matrix (per-host fallback)...");
        let output = Command::new("nix")
            .args([
                "eval",
                "--json",
                &format!("{}#nixosConfigurations", flake_path.display()),
                "--apply",
                "builtins.attrNames",
            ])
            .output()
            .await;

        pb.finish_and_clear();

        if output.is_err() {
            return Err(NodError::discovery_failure("failed to launch `nix eval`"));
        }
        let output = output.unwrap();

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(NodError::discovery_failure(stderr));
        }

        let parsed = serde_json::from_slice::<Vec<String>>(&output.stdout);
        if parsed.is_err() {
            return Err(NodError::parse_failure("host discovery JSON"));
        }
        let host_names = parsed.unwrap();

        let mut join_set = JoinSet::new();
        let semaphore = Arc::new(Semaphore::new(8));

        for name in host_names.iter().cloned() {
            let sem = semaphore.clone();
            let flake_path_buf = flake_path.to_path_buf();
            join_set.spawn(async move {
                let _permit = sem.acquire().await;
                let meta = Self::eval_host_meta(&flake_path_buf, &name).await;
                (name, meta)
            });
        }

        let mut meta_results = Vec::with_capacity(host_names.len());
        while let Some(res) = join_set.join_next().await {
            if let Ok(item) = res {
                meta_results.push(item);
            }
        }

        // Preserve deterministic host ordering matching nixosConfigurations attribute set
        meta_results.sort_by_key(|(name, _)| {
            host_names
                .iter()
                .position(|n| n == name)
                .unwrap_or(usize::MAX)
        });

        Ok(meta_results)
    }

    /// Builds the flake installable for one closure attribute.
    fn installable(flake_path: &Path, closure_attr: &str) -> String {
        format!(
            "{}#{}",
            flake_path.display(),
            closure_attr.trim_start_matches('#')
        )
    }

    /// The argv of one batched, build-free resolution (ADR-071).
    fn resolve_args(installables: &[String]) -> Vec<String> {
        let mut args = vec![
            "build".to_string(),
            "--dry-run".to_string(),
            "--json".to_string(),
            "--no-link".to_string(),
        ];
        args.extend(installables.iter().cloned());
        args
    }

    /// The argv of one batched local realization (ADR-071).
    ///
    /// Remote builders are node capability peers routed through `exec.build`;
    /// the local Nix CLI never receives SSH builder arguments.
    fn realize_args(drvs: &[String]) -> Vec<String> {
        let mut args = vec!["--realise".to_string(), "--keep-going".to_string()];
        args.extend(drvs.iter().cloned());
        args
    }

    /// Converts one `nix build --dry-run --json` entry into a declared closure.
    fn declared_from_entry(
        target: &str,
        entry: BuildJsonEntry,
    ) -> Result<DeclaredClosure, NodError> {
        let out = entry.outputs.get("out").ok_or_else(|| {
            NodError::evaluation(format!(
                "nix build --dry-run returned no `out` output for '{target}'"
            ))
        })?;
        let drv_path = PathBuf::from(entry.drv_path);
        let out_path = PathBuf::from(out);
        if !drv_path.starts_with("/nix/store/") || !out_path.starts_with("/nix/store/") {
            return Err(NodError::evaluation(format!(
                "target '{target}' resolved to a path outside the Nix store"
            )));
        }
        Ok(DeclaredClosure {
            target: target.to_string(),
            drv_path,
            out_path,
        })
    }

    /// The last part of a Nix stderr, for a per-target failure detail.
    fn stderr_tail(stderr: &[u8]) -> String {
        let text = String::from_utf8_lossy(stderr);
        let text = text.trim();
        if text.is_empty() {
            return "nix reported no detail".to_string();
        }
        let mut chars = text.chars().rev().take(2_000).collect::<Vec<_>>();
        chars.reverse();
        chars.into_iter().collect()
    }

    /// Parses the output of `nix-store --check-validity --print-invalid`.
    fn parse_invalid(stdout: &[u8]) -> HashSet<PathBuf> {
        String::from_utf8_lossy(stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect()
    }

    /// Resolves one request on its own, for per-target attribution after a
    /// failed batch.
    async fn resolve_one(
        canonical: &Path,
        request: &ClosureRequest,
        _verbose: bool,
    ) -> Result<DeclaredClosure, NodError> {
        let attr = request.closure_attr.as_deref().ok_or_else(|| {
            NodError::config(format!(
                "target '{}' declares no closure to build",
                request.target
            ))
        })?;
        let installable = Self::installable(canonical, attr);
        let args = Self::resolve_args(std::slice::from_ref(&installable));
        let output = Command::new("nix")
            .args(&args)
            .output()
            .await
            .map_err(|error| {
                NodError::evaluation(format!(
                    "failed to launch `nix build --dry-run` for '{}': {error}",
                    request.target
                ))
            })?;
        if !output.status.success() {
            return Err(NodError::evaluation(format!(
                "cannot resolve closure for '{}': {}",
                request.target,
                Self::stderr_tail(&output.stderr)
            )));
        }
        let entries =
            serde_json::from_slice::<Vec<BuildJsonEntry>>(&output.stdout).map_err(|_| {
                NodError::parse_failure(format!(
                    "nix build --dry-run JSON for '{}'",
                    request.target
                ))
            })?;
        let entry = entries.into_iter().next().ok_or_else(|| {
            NodError::evaluation(format!(
                "nix build --dry-run returned no result for '{}'",
                request.target
            ))
        })?;
        Self::declared_from_entry(&request.target, entry)
    }

    /// Resolves a batch of declared closures in one invocation, falling back
    /// to per-target evaluation when the batch cannot be attributed.
    async fn resolve_batch_with_canonical(
        &self,
        canonical: &Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
        let mut outcomes = requests
            .iter()
            .map(|_| Err(NodError::internal("closure was not resolved")))
            .collect::<Vec<_>>();
        let mut included = Vec::new();
        let mut installables = Vec::new();

        for (index, request) in requests.iter().enumerate() {
            if let Some(declared) = &request.declared {
                outcomes[index] = Ok(declared.clone());
                continue;
            }
            let Some(attr) = request.closure_attr.as_deref() else {
                outcomes[index] = Err(NodError::config(format!(
                    "target '{}' declares no closure to build",
                    request.target
                )));
                continue;
            };
            included.push(index);
            installables.push(Self::installable(canonical, attr));
        }

        if installables.is_empty() {
            return Ok(requests
                .iter()
                .zip(outcomes)
                .map(|(request, result)| TargetResult {
                    target: request.target.clone(),
                    result,
                })
                .collect());
        }

        let start = Instant::now();
        let args = Self::resolve_args(&installables);
        let output = Command::new("nix").args(&args).output().await;

        if let Ok(output) = &output {
            if output.status.success() {
                if let Ok(entries) = serde_json::from_slice::<Vec<BuildJsonEntry>>(&output.stdout) {
                    if entries.len() == included.len() {
                        for (slot, entry) in included.iter().zip(entries) {
                            outcomes[*slot] =
                                Self::declared_from_entry(&requests[*slot].target, entry);
                        }
                        if verbose {
                            println!(
                                "  {}",
                                format!(
                                    "Resolved {} closure(s) in {:?}",
                                    installables.len(),
                                    start.elapsed()
                                )
                                .dimmed()
                            );
                        }
                        return Ok(requests
                            .iter()
                            .zip(outcomes)
                            .map(|(request, result)| TargetResult {
                                target: request.target.clone(),
                                result,
                            })
                            .collect());
                    }
                }
            }
        }

        // A batch carries no per-target attribution when Nix cannot evaluate it
        // (it emits no JSON at all). Resolve each target separately so one
        // broken host does not hide the closable rest.
        let semaphore = Arc::new(Semaphore::new(8));
        let mut set = JoinSet::new();
        for index in included {
            let canonical = canonical.to_path_buf();
            let request = requests[index].clone();
            let permit = semaphore.clone();
            set.spawn(async move {
                let _permit = permit.acquire().await;
                let result = Self::resolve_one(&canonical, &request, verbose).await;
                (index, result)
            });
        }
        while let Some(joined) = set.join_next().await {
            let (index, result) = joined
                .map_err(|error| NodError::internal(format!("resolve task failed: {error}")))?;
            outcomes[index] = result;
        }

        Ok(requests
            .iter()
            .zip(outcomes)
            .map(|(request, result)| TargetResult {
                target: request.target.clone(),
                result,
            })
            .collect())
    }

    /// Attributes one realization outcome using output validity: a valid
    /// output succeeds even when a sibling failed; an invalid output inherits
    /// the command failure detail or a missing-output error.
    fn realization_result(
        target: &str,
        outcome: Result<DeclaredClosure, NodError>,
        invalid: &HashSet<PathBuf>,
        output_success: bool,
        stderr: &str,
    ) -> TargetResult<RealizedClosure> {
        let result = match outcome {
            Err(error) => Err(error),
            Ok(declared) => {
                if invalid.contains(&declared.out_path) {
                    let detail = if output_success {
                        "the output is missing after `nix-store --realise`".to_string()
                    } else {
                        stderr.to_string()
                    };
                    Err(NodError::build_failure(target, detail))
                } else {
                    Ok(RealizedClosure {
                        target: target.to_string(),
                        path: declared.out_path,
                        provenance: None,
                    })
                }
            }
        };
        TargetResult {
            target: target.to_string(),
            result,
        }
    }

    /// Asks Nix which of `outputs` are not valid store paths.
    async fn invalid_outputs(outputs: &[PathBuf]) -> HashSet<PathBuf> {
        if outputs.is_empty() {
            return HashSet::new();
        }
        let mut args = vec![
            "--check-validity".to_string(),
            "--print-invalid".to_string(),
        ];
        args.extend(outputs.iter().map(|path| path.display().to_string()));
        match Command::new("nix-store").args(&args).output().await {
            Ok(output) if output.status.success() => Self::parse_invalid(&output.stdout),
            _ => outputs
                .iter()
                .filter(|path| !path.exists())
                .cloned()
                .collect(),
        }
    }

    /// Realizes a batch of closures in one `nix-store --realise` invocation.
    async fn realize_with_canonical(
        &self,
        canonical: &Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
        let mut resolved = Vec::with_capacity(requests.len());
        let mut missing = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            match &request.declared {
                Some(declared) => resolved.push(Ok(declared.clone())),
                None => {
                    resolved.push(Err(NodError::internal("closure was not resolved")));
                    missing.push(index);
                }
            }
        }

        if !missing.is_empty() {
            let subset = missing
                .iter()
                .map(|index| requests[*index].clone())
                .collect::<Vec<_>>();
            let subset_results = self
                .resolve_batch_with_canonical(canonical, &subset, verbose)
                .await?;
            for (slot, outcome) in missing.into_iter().zip(subset_results) {
                resolved[slot] = outcome.result;
            }
        }

        let mut drvs = Vec::new();
        let mut outputs = Vec::new();
        for declared in resolved.iter().flatten() {
            drvs.push(declared.drv_path.display().to_string());
            outputs.push(declared.out_path.clone());
        }

        if drvs.is_empty() {
            return Ok(requests
                .iter()
                .zip(resolved)
                .map(|(request, result)| TargetResult {
                    target: request.target.clone(),
                    result: result.map(|declared| RealizedClosure {
                        target: request.target.clone(),
                        path: declared.out_path,
                        provenance: None,
                    }),
                })
                .collect());
        }

        let pb = Self::create_braille_spinner(&format!("Building {} closure(s)...", drvs.len()));
        let start = Instant::now();
        let args = Self::realize_args(&drvs);
        let output = Command::new("nix-store").args(&args).output().await;
        pb.finish_and_clear();

        let output = output.map_err(|error| {
            NodError::evaluation(format!("failed to launch `nix-store --realise`: {error}"))
        })?;
        let invalid = Self::invalid_outputs(&outputs).await;
        let stderr = Self::stderr_tail(&output.stderr);

        let mut results = Vec::with_capacity(requests.len());
        for (request, outcome) in requests.iter().zip(resolved) {
            results.push(Self::realization_result(
                &request.target,
                outcome,
                &invalid,
                output.status.success(),
                &stderr,
            ));
        }

        if verbose {
            let built = results
                .iter()
                .filter(|result| result.result.is_ok())
                .count();
            println!(
                "  {}",
                format!(
                    "Realized {built}/{} closure(s) in {:?}",
                    results.len(),
                    start.elapsed()
                )
                .dimmed()
            );
        }

        Ok(results)
    }
}

impl NixCliEvaluator {
    /// Resolves a flake reference to a pinned source snapshot.
    ///
    /// Normal checkouts fall back to the checkout path when Nix metadata is
    /// unavailable (preserving offline/tests behavior). Historical revision
    /// resolution is fail-closed: an unavailable target must never silently
    /// evaluate the current checkout instead.
    async fn resolve_flake_reference(
        &self,
        reference: &str,
        canonical: &Path,
        fallback_revision: &str,
        flake_path: &Path,
        fail_closed: bool,
    ) -> Result<SourceSnapshot, NodError> {
        self.resolve_flake_reference_with_lock_mode(
            reference,
            canonical,
            fallback_revision,
            flake_path,
            fail_closed,
            false,
        )
        .await
    }

    async fn resolve_flake_reference_with_lock_mode(
        &self,
        reference: &str,
        canonical: &Path,
        fallback_revision: &str,
        flake_path: &Path,
        fail_closed: bool,
        read_only_lock: bool,
    ) -> Result<SourceSnapshot, NodError> {
        let fallback = Self::source_fallback_revision(None, fallback_revision, canonical);
        let checkout = || SourceSnapshot::checkout(fallback.clone(), flake_path);
        let mut metadata_args = vec!["flake", "metadata", "--json"];
        if read_only_lock {
            metadata_args.extend_from_slice(&[
                "--no-update-lock-file",
                "--no-write-lock-file",
                "--option",
                "allow-import-from-derivation",
                "false",
            ]);
        }
        let output = Command::new("nix")
            .args(&metadata_args)
            .arg(reference)
            .output()
            .await;
        let output = match output {
            Ok(output) => output,
            Err(error) if fail_closed => {
                return Err(NodError::evaluation(format!(
                    "cannot resolve flake reference {reference} at revision {fallback_revision}: {error}"
                )))
            }
            Err(_) => return Ok(checkout()),
        };
        if !output.status.success() {
            if fail_closed {
                return Err(NodError::evaluation(format!(
                    "cannot resolve flake reference {reference} at revision {fallback_revision}: {}",
                    Self::stderr_tail(&output.stderr)
                )));
            }
            return Ok(checkout());
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
            if fail_closed {
                return Err(NodError::evaluation(format!(
                    "nix flake metadata returned invalid JSON for {reference}"
                )));
            }
            return Ok(checkout());
        };
        let mut snapshot = Self::parse_source_snapshot(&value, fallback_revision, canonical);
        if fail_closed {
            snapshot.revision = fallback_revision.to_string();
            if !snapshot.pinned {
                return Err(NodError::evaluation(format!(
                    "revision {fallback_revision} did not resolve to a pinned source snapshot"
                )));
            }
        }
        if !Self::source_snapshot_needs_materialization(&snapshot, |path| path.exists()) {
            return Ok(snapshot);
        }
        // Nix/CppNix reports the computed `/nix/store/...-source` path without
        // writing it to the store. Prefetch materializes that same source.
        let mut prefetch_args = vec!["flake", "prefetch", "--json"];
        if read_only_lock {
            prefetch_args.extend_from_slice(&[
                "--no-update-lock-file",
                "--no-write-lock-file",
                "--option",
                "allow-import-from-derivation",
                "false",
            ]);
        }
        let output = Command::new("nix")
            .args(&prefetch_args)
            .arg(reference)
            .output()
            .await;
        let output = match output {
            Ok(output) => output,
            Err(error) if fail_closed => {
                return Err(NodError::evaluation(format!(
                    "cannot materialize revision {fallback_revision}: {error}"
                )))
            }
            Err(_) => return Ok(checkout()),
        };
        if !output.status.success() {
            if fail_closed {
                return Err(NodError::evaluation(format!(
                    "cannot materialize revision {fallback_revision}: {}",
                    Self::stderr_tail(&output.stderr)
                )));
            }
            return Ok(checkout());
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
            if fail_closed {
                return Err(NodError::evaluation(format!(
                    "nix flake prefetch returned invalid JSON for revision {fallback_revision}"
                )));
            }
            return Ok(checkout());
        };
        match Self::apply_prefetch_snapshot(&snapshot, &value, |path| path.exists()) {
            Some(snapshot) => Ok(snapshot),
            None if fail_closed => Err(NodError::evaluation(format!(
                "revision {fallback_revision} is not available as a materialized source snapshot"
            ))),
            None => Ok(checkout()),
        }
    }

    /// Deterministic non-empty revision fallback for path flakes that have no
    /// Git commit. Prefer the flake's locked source digest/path, then the
    /// canonical checkout path; explicit fallback revisions always win.
    fn source_fallback_revision(
        value: Option<&serde_json::Value>,
        fallback_revision: &str,
        flake_path: &Path,
    ) -> String {
        if !fallback_revision.trim().is_empty() {
            return fallback_revision.to_string();
        }
        if let Some(digest) = value.and_then(|value| {
            value
                .pointer("/locked/narHash")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.get("narHash").and_then(serde_json::Value::as_str))
        }) {
            return format!("unpinned:{digest}");
        }
        if let Some(source_path) = value.and_then(|value| {
            value
                .pointer("/locked/path")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.get("path").and_then(serde_json::Value::as_str))
        }) {
            return format!("unpinned:{source_path}");
        }
        format!("unpinned:{}", flake_path.display())
    }

    /// Parses `nix flake metadata --json` into a pinned source snapshot,
    /// falling back to the checkout path when no store path is reported.
    pub fn parse_source_snapshot(
        value: &serde_json::Value,
        fallback_revision: &str,
        flake_path: &Path,
    ) -> SourceSnapshot {
        let fallback = Self::source_fallback_revision(Some(value), fallback_revision, flake_path);
        let revision = value
            .pointer("/locked/rev")
            .and_then(serde_json::Value::as_str)
            .filter(|rev| !rev.is_empty())
            .or_else(|| {
                value
                    .get("dirtyRevision")
                    .and_then(serde_json::Value::as_str)
                    .filter(|rev| !rev.is_empty())
            })
            .or_else(|| {
                value
                    .pointer("/locked/dirtyRev")
                    .and_then(serde_json::Value::as_str)
                    .filter(|rev| !rev.is_empty())
            })
            .or_else(|| {
                value
                    .get("revision")
                    .and_then(serde_json::Value::as_str)
                    .filter(|rev| !rev.is_empty())
            })
            .unwrap_or(&fallback)
            .to_string();
        let digest = value
            .pointer("/locked/narHash")
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("nar_hash").and_then(serde_json::Value::as_str))
            .map(str::to_string);
        let store_path = value
            .get("path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| path.starts_with("/nix/store/"))
            .map(PathBuf::from);
        match store_path {
            Some(source_path) => SourceSnapshot {
                revision,
                source_path,
                digest,
                pinned: true,
            },
            None => SourceSnapshot {
                revision,
                source_path: flake_path.to_path_buf(),
                digest,
                pinned: false,
            },
        }
    }

    /// Parses the materialized store path from `nix flake prefetch --json`.
    ///
    /// CppNix returns `storePath` alongside locked/original metadata; some
    /// Nix/Lix variants also expose `path`.
    fn parse_prefetch_store_path(value: &serde_json::Value) -> Option<PathBuf> {
        ["storePath", "path"].into_iter().find_map(|key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|path| path.starts_with("/nix/store/"))
                .map(PathBuf::from)
        })
    }

    /// Whether a metadata snapshot needs `nix flake prefetch` before use.
    ///
    /// CppNix's `nix flake metadata --json` computes the `/nix/store/...-source`
    /// path without materializing it; Lix already writes it to the store.
    fn source_snapshot_needs_materialization<F>(snapshot: &SourceSnapshot, path_exists: F) -> bool
    where
        F: Fn(&Path) -> bool,
    {
        snapshot.pinned && !path_exists(&snapshot.source_path)
    }

    /// Applies `nix flake prefetch --json` output to a pinned snapshot, only
    /// accepting an existing `/nix/store/...` path.
    fn apply_prefetch_snapshot<F>(
        snapshot: &SourceSnapshot,
        prefetch_value: &serde_json::Value,
        path_exists: F,
    ) -> Option<SourceSnapshot>
    where
        F: Fn(&Path) -> bool,
    {
        let source_path = Self::parse_prefetch_store_path(prefetch_value)?;
        if !path_exists(&source_path) {
            return None;
        }
        let mut updated = snapshot.clone();
        updated.source_path = source_path;
        updated.pinned = true;
        Some(updated)
    }
}

#[async_trait]
impl EvaluatorPort for NixCliEvaluator {
    async fn discover_hosts(
        &self,
        flake_path: &Path,
        verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        // Kept for compatibility / the port contract; the default behaviour is
        // strict (any per-host failure is a hard error), matching the legacy
        // semantics this method always had.
        self.discover_hosts_strict(flake_path, verbose).await
    }

    async fn discover_hosts_strict(
        &self,
        flake_path: &Path,
        verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        let start = Instant::now();
        let meta_results = self.eval_host_metas(flake_path).await?;
        let results = Self::collect_hosts(meta_results);
        // Strict: the first per-host metadata eval/parse failure is a hard
        // error carrying the failing host's name (AC3).
        let hosts = Self::resolve_hosts(results, false)?;
        if verbose {
            println!(
                "  {}",
                format!("Discovered {} hosts in {:?}", hosts.len(), start.elapsed()).dimmed()
            );
        }
        Ok(hosts)
    }

    async fn discover_hosts_degraded(
        &self,
        flake_path: &Path,
        verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        let start = Instant::now();
        let meta_results = self.eval_host_metas(flake_path).await?;
        let results = Self::collect_hosts(meta_results);
        // Degraded: a failing host's metadata is skipped and reported via a
        // warning naming it, while the rest of the fleet is still returned
        // (AC2/AC6). Only a whole-matrix failure (already surfaced by
        // `eval_host_metas`) hard-fails.
        let hosts = Self::resolve_hosts(results, true)?;
        if verbose {
            println!(
                "  {}",
                format!("Discovered {} hosts in {:?}", hosts.len(), start.elapsed()).dimmed()
            );
        }
        Ok(hosts)
    }

    async fn resolve_source_snapshot(
        &self,
        flake_path: &Path,
        fallback_revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        let canonical = match Self::canonical_flake(flake_path) {
            Ok(path) => path,
            Err(_) => {
                let fallback = Self::source_fallback_revision(None, fallback_revision, flake_path);
                return Ok(SourceSnapshot::checkout(fallback, flake_path));
            }
        };
        let reference = canonical.to_string_lossy().into_owned();
        self.resolve_flake_reference(&reference, &canonical, fallback_revision, flake_path, false)
            .await
    }

    async fn resolve_source_snapshot_at_revision(
        &self,
        flake_path: &Path,
        revision: &str,
    ) -> Result<SourceSnapshot, NodError> {
        let canonical = Self::canonical_flake(flake_path)?;
        let reference = format!("git+file://{}?rev={revision}", canonical.display());
        self.resolve_flake_reference(&reference, &canonical, revision, flake_path, true)
            .await
    }

    async fn resolve_closures(
        &self,
        flake_path: &Path,
        requests: &[ClosureRequest],
        verbose: bool,
    ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
        let canonical = Self::canonical_flake(flake_path)?;
        let pb =
            Self::create_braille_spinner(&format!("Resolving {} closure(s)...", requests.len()));
        let result = self
            .resolve_batch_with_canonical(&canonical, requests, verbose)
            .await;
        pb.finish_and_clear();
        result
    }

    async fn realize_closures<'a>(
        &self,
        flake_path: &Path,
        requests: &[ClosureRequest],
        builder: Option<&'a BuilderHost>,
        verbose: bool,
    ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
        if builder.is_some() {
            return Err(NodError::capability(
                "capability.unavailable",
                "remote builders are node peers routed through the exec.build capability; the local Nix evaluator does not configure remote builders",
            ));
        }
        let canonical = Self::canonical_flake(flake_path)?;
        self.realize_with_canonical(&canonical, requests, verbose)
            .await
    }

    async fn build_toplevel<'a>(
        &self,
        flake_path: &Path,
        host_name: &str,
        closure_attr: Option<String>,
        builder: Option<&'a BuilderHost>,
        verbose: bool,
    ) -> Result<PathBuf, NodError> {
        let pb = Self::create_braille_spinner(&format!("Building closure for {}...", host_name));

        // The attribute was resolved once, at discovery, by the expression that knows
        // whether a name is a host or an inventory target. A target without one is
        // never built: selection skips it by name, so reaching this is a bug made
        // audible rather than a failed `nix build`.
        let Some(attr) = closure_attr else {
            return Err(NodError::config(format!(
                "target '{host_name}' declares no closure to build: nod tracks its reachability, not a generation"
            )));
        };
        let canonical = Self::canonical_flake(flake_path)?;
        let flake_attr = Self::installable(&canonical, &attr);

        let start = Instant::now();

        if builder.is_some() {
            return Err(NodError::capability(
                "capability.unavailable",
                "remote builders are node peers routed through the exec.build capability; the local Nix evaluator does not configure remote builders",
            ));
        }
        let args = vec![
            "build".to_string(),
            "--json".to_string(),
            flake_attr,
            "--no-link".to_string(),
        ];

        let output = Command::new("nix").args(&args).output().await;

        pb.finish_and_clear();

        let output = output.map_err(|error| {
            NodError::evaluation(format!(
                "failed to launch `nix build` for '{host_name}': {error}"
            ))
        })?;
        if !output.status.success() {
            return Err(NodError::build_failure(
                host_name,
                Self::stderr_tail(&output.stderr),
            ));
        }

        let entries = serde_json::from_slice::<Vec<BuildJsonEntry>>(&output.stdout)
            .map_err(|_| NodError::parse_failure("nix build JSON"))?;
        let entry = entries
            .into_iter()
            .next()
            .ok_or_else(|| NodError::parse_failure("nix build returned no result"))?;
        let declared = Self::declared_from_entry(host_name, entry)?;

        if verbose {
            println!(
                "  {}",
                format!(
                    "Build completed in {:?} -> {}",
                    start.elapsed(),
                    declared.out_path.display()
                )
                .dimmed()
            );
        }

        Ok(declared.out_path)
    }

    async fn eval_expr(
        &self,
        flake_path: &Path,
        host_name: &str,
        expr: &str,
        json: bool,
    ) -> Result<String, NodError> {
        let clean_expr = expr.trim();
        let attr_path = if clean_expr.starts_with("config.")
            || clean_expr.starts_with("options.")
            || clean_expr.starts_with("pkgs.")
        {
            format!(
                "{}#nixosConfigurations.{host_name}.{clean_expr}",
                flake_path.display()
            )
        } else {
            format!(
                "{}#nixosConfigurations.{host_name}.config.{clean_expr}",
                flake_path.display()
            )
        };

        let mut args = vec!["eval".to_string(), attr_path];
        if json {
            args.push("--json".to_string());
        }

        let output = Command::new("nix")
            .args(&args)
            .output()
            .await
            .map_err(|e| NodError::evaluation(format!("failed to launch nix eval: {e}")))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(NodError::evaluation(format!(
                "nix eval failed for {host_name}: {stderr}"
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installable_trims_a_leading_hash() {
        assert_eq!(
            NixCliEvaluator::installable(
                Path::new("/flake"),
                "#nixosConfigurations.atlas.config.system.build.toplevel"
            ),
            "/flake#nixosConfigurations.atlas.config.system.build.toplevel"
        );
    }

    #[test]
    fn resolve_args_are_build_free_and_batched() {
        let args = NixCliEvaluator::resolve_args(&["/flake#a".to_string(), "/flake#b".to_string()]);
        assert_eq!(args[0], "build");
        assert!(args.iter().any(|arg| arg == "--dry-run"));
        assert!(args.iter().any(|arg| arg == "--json"));
        assert!(args.iter().any(|arg| arg == "--no-link"));
        assert!(!args.iter().any(|arg| arg == "--builders"));
        assert_eq!(&args[args.len() - 2..], ["/flake#a", "/flake#b"]);
    }

    #[test]
    fn realize_args_use_keep_going_without_ssh_builders() {
        let args = NixCliEvaluator::realize_args(&[
            "/nix/store/a.drv".to_string(),
            "/nix/store/b.drv".to_string(),
        ]);
        assert_eq!(args[0], "--realise");
        assert!(args.iter().any(|arg| arg == "--keep-going"));
        assert!(!args.iter().any(|arg| arg == "--option"));
        assert!(!args.iter().any(|arg| arg.contains("ssh://")));
        assert_eq!(
            &args[args.len() - 2..],
            ["/nix/store/a.drv", "/nix/store/b.drv"]
        );
    }

    #[test]
    fn declared_from_entry_parses_the_out_output() {
        let entry = BuildJsonEntry {
            drv_path: "/nix/store/a.drv".to_string(),
            outputs: BTreeMap::from([("out".to_string(), "/nix/store/a-system".to_string())]),
        };
        let declared = NixCliEvaluator::declared_from_entry("atlas", entry).unwrap();
        assert_eq!(declared.target, "atlas");
        assert_eq!(declared.drv_path, PathBuf::from("/nix/store/a.drv"));
        assert_eq!(declared.out_path, PathBuf::from("/nix/store/a-system"));
    }

    #[test]
    fn declared_from_entry_rejects_a_path_outside_the_store() {
        let entry = BuildJsonEntry {
            drv_path: "/tmp/a.drv".to_string(),
            outputs: BTreeMap::from([("out".to_string(), "/nix/store/a-system".to_string())]),
        };
        let error = NixCliEvaluator::declared_from_entry("atlas", entry).unwrap_err();
        assert!(error.to_string().contains("outside the Nix store"));
    }

    #[test]
    fn declared_from_entry_requires_an_out_output() {
        let entry = BuildJsonEntry {
            drv_path: "/nix/store/a.drv".to_string(),
            outputs: BTreeMap::new(),
        };
        let error = NixCliEvaluator::declared_from_entry("atlas", entry).unwrap_err();
        assert!(error.to_string().contains("no `out` output"));
    }

    #[test]
    fn parse_invalid_reads_one_path_per_line() {
        let invalid =
            NixCliEvaluator::parse_invalid(b"/nix/store/a-system\n\n/nix/store/b-system\n");
        assert_eq!(invalid.len(), 2);
        assert!(invalid.contains(&PathBuf::from("/nix/store/a-system")));
        assert!(invalid.contains(&PathBuf::from("/nix/store/b-system")));
    }

    #[test]
    fn stderr_tail_keeps_the_end_and_never_panics_on_unicode() {
        let stderr = format!("{}boom", "x".repeat(3_000)).into_bytes();
        let tail = NixCliEvaluator::stderr_tail(&stderr);
        assert!(tail.ends_with("boom"));
        assert!(tail.chars().count() <= 2_000);
        assert_eq!(NixCliEvaluator::stderr_tail(b""), "nix reported no detail");
    }

    #[tokio::test]
    #[ignore = "requires a working Nix installation"]
    async fn resolves_and_realizes_a_temporary_flake() {
        let dir = tempfile::tempdir().unwrap();
        let unique = format!(
            "{}-{}",
            std::process::id(),
            dir.path().file_name().unwrap_or_default().to_string_lossy()
        );
        let flake = format!(
            r#"{{
  outputs = {{ self }}: let
    mk = name: derivation {{
      inherit name;
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" "echo $name > $out" ];
    }};
  in {{
    a = mk "nod-a-{unique}";
    b = mk "nod-b-{unique}";
  }};
}}"#
        );
        std::fs::write(dir.path().join("flake.nix"), flake).unwrap();

        let evaluator = NixCliEvaluator::new();
        let requests = vec![
            ClosureRequest::new("a", Some("#a".to_string())),
            ClosureRequest::new("b", Some("#b".to_string())),
        ];
        let declared = evaluator
            .resolve_closures(dir.path(), &requests, false)
            .await
            .unwrap();
        assert_eq!(declared.len(), 2);
        let declared = declared
            .into_iter()
            .map(|result| result.result.unwrap())
            .collect::<Vec<_>>();
        assert!(declared.iter().all(|closure| closure.drv_path.exists()));

        let realize_requests = declared
            .iter()
            .map(|closure| {
                ClosureRequest::with_declared(closure.target.clone(), None, closure.clone())
            })
            .collect::<Vec<_>>();
        let realized = evaluator
            .realize_closures(dir.path(), &realize_requests, None, false)
            .await
            .unwrap();
        assert!(realized
            .iter()
            .all(|result| result.result.as_ref().unwrap().path.exists()));

        let built = evaluator
            .build_toplevel(dir.path(), "a", Some("#a".to_string()), None, false)
            .await
            .unwrap();
        assert!(built.exists());
    }

    #[tokio::test]
    #[ignore = "requires a working Nix installation"]
    async fn a_failed_build_is_attributed_and_healthy_closures_still_realize() {
        let dir = tempfile::tempdir().unwrap();
        let unique = format!(
            "{}-{}",
            std::process::id(),
            dir.path().file_name().unwrap_or_default().to_string_lossy()
        );
        let flake = format!(
            r#"{{
  outputs = {{ self }}: let
    mk = name: script: derivation {{
      inherit name;
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" script ];
    }};
  in {{
    healthy = mk "nod-healthy-{unique}" "echo healthy > $out";
    broken = mk "nod-broken-{unique}" "echo boom >&2; exit 1";
  }};
}}"#
        );
        std::fs::write(dir.path().join("flake.nix"), flake).unwrap();

        let evaluator = NixCliEvaluator::new();
        let requests = vec![
            ClosureRequest::new("healthy", Some("#healthy".to_string())),
            ClosureRequest::new("broken", Some("#broken".to_string())),
        ];
        let declared = evaluator
            .resolve_closures(dir.path(), &requests, false)
            .await
            .unwrap();
        let requests = declared
            .into_iter()
            .map(|result| {
                let closure = result.result.unwrap();
                ClosureRequest::with_declared(closure.target.clone(), None, closure)
            })
            .collect::<Vec<_>>();

        let realized = evaluator
            .realize_closures(dir.path(), &requests, None, false)
            .await
            .unwrap();
        let healthy = realized
            .iter()
            .find(|result| result.target == "healthy")
            .unwrap();
        assert!(healthy.result.as_ref().unwrap().path.exists());
        let broken = realized
            .iter()
            .find(|result| result.target == "broken")
            .unwrap();
        let error = broken.result.as_ref().unwrap_err().to_string();
        assert!(error.contains("broken"), "got: {error}");
    }

    #[test]
    fn validity_distinguishes_healthy_outputs_from_failed_ones() {
        let healthy = DeclaredClosure {
            target: "healthy".to_string(),
            drv_path: PathBuf::from("/nix/store/healthy.drv"),
            out_path: PathBuf::from("/nix/store/healthy-out"),
        };
        let broken = DeclaredClosure {
            target: "broken".to_string(),
            drv_path: PathBuf::from("/nix/store/broken.drv"),
            out_path: PathBuf::from("/nix/store/broken-out"),
        };
        let invalid = HashSet::from([broken.out_path.clone()]);

        let good = NixCliEvaluator::realization_result(
            "healthy",
            Ok(healthy.clone()),
            &invalid,
            false,
            "sibling failed",
        );
        assert_eq!(
            good.result.unwrap(),
            RealizedClosure {
                target: "healthy".to_string(),
                path: healthy.out_path,
                provenance: None,
            }
        );

        let failed = NixCliEvaluator::realization_result(
            "broken",
            Ok(broken),
            &invalid,
            false,
            "build failed for broken",
        );
        let detail = failed.result.unwrap_err().to_string();
        assert!(detail.contains("broken"), "got: {detail}");
        assert!(detail.contains("build failed"), "got: {detail}");
    }

    #[test]
    fn unit_struct_is_constructible_and_send_sync() {
        let evaluator = NixCliEvaluator::new();
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NixCliEvaluator>();
        let _ = evaluator;
    }

    #[test]
    fn flake_metadata_resolves_pinned_source_and_falls_back_to_checkout() {
        let metadata = serde_json::json!({
            "path": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source",
            "locked": {"rev": "abc123", "narHash": "sha256-abc"}
        });
        let pinned =
            NixCliEvaluator::parse_source_snapshot(&metadata, "fallback", Path::new("/repo"));
        assert!(pinned.pinned);
        assert_eq!(pinned.revision, "abc123");
        assert_eq!(
            pinned.source_path,
            PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source")
        );
        assert_eq!(pinned.digest.as_deref(), Some("sha256-abc"));

        let dirty = serde_json::json!({
            "path": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source",
            "dirtyRevision": "def456-dirty",
            "locked": {"narHash": "sha256-def"}
        });
        let parsed = NixCliEvaluator::parse_source_snapshot(&dirty, "fallback", Path::new("/repo"));
        assert_eq!(parsed.revision, "def456-dirty");

        let fallback = NixCliEvaluator::parse_source_snapshot(
            &serde_json::json!({"locked": {"narHash": "sha256-abc"}}),
            "fallback",
            Path::new("/repo"),
        );
        assert!(!fallback.pinned);
        assert_eq!(fallback.revision, "fallback");
        assert_eq!(fallback.source_path, PathBuf::from("/repo"));

        // Path flakes without a Git revision still receive a deterministic
        // non-empty source identity so rollout state validation and semantic
        // resume checks never see an empty revision.
        let local = NixCliEvaluator::parse_source_snapshot(
            &serde_json::json!({
                "path": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source",
                "locked": {"narHash": "sha256-local"}
            }),
            "",
            Path::new("/repo"),
        );
        assert!(local.pinned);
        assert_eq!(local.revision, "unpinned:sha256-local");
        assert_eq!(
            NixCliEvaluator::source_fallback_revision(None, "", Path::new("/repo")),
            "unpinned:/repo"
        );
    }

    #[test]
    fn prefetch_output_prefers_store_path_and_falls_back_to_path() {
        let cppnix = serde_json::json!({
            "hash": "sha256-abc",
            "locked": {"rev": "abc123"},
            "original": {"type": "git", "url": "file:///repo"},
            "storePath": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"
        });
        assert_eq!(
            NixCliEvaluator::parse_prefetch_store_path(&cppnix),
            Some(PathBuf::from(
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"
            ))
        );

        let fallback = serde_json::json!({
            "storePath": null,
            "path": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source"
        });
        assert_eq!(
            NixCliEvaluator::parse_prefetch_store_path(&fallback),
            Some(PathBuf::from(
                "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source"
            ))
        );

        assert_eq!(
            NixCliEvaluator::parse_prefetch_store_path(
                &serde_json::json!({"storePath": "/tmp/not-a-store-path"})
            ),
            None
        );
        assert_eq!(
            NixCliEvaluator::parse_prefetch_store_path(&serde_json::json!({"hash": "sha256-x"})),
            None
        );
    }

    #[test]
    fn metadata_existing_source_path_skips_prefetch_and_missing_path_uses_prefetch_result() {
        let metadata = serde_json::json!({
            "path": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source",
            "locked": {"rev": "abc123", "narHash": "sha256-abc"}
        });
        let snapshot =
            NixCliEvaluator::parse_source_snapshot(&metadata, "fallback", Path::new("/repo"));
        assert!(snapshot.pinned);

        // Lix: metadata path already exists -> no prefetch is needed.
        assert!(!NixCliEvaluator::source_snapshot_needs_materialization(
            &snapshot,
            |path| path == snapshot.source_path.as_path()
        ));

        // CppNix: metadata path is absent -> prefetch is needed.
        assert!(NixCliEvaluator::source_snapshot_needs_materialization(
            &snapshot,
            |_| false
        ));

        // Not-pinned checkout snapshots are never prefetched.
        let checkout = SourceSnapshot::checkout("fallback", "/repo");
        assert!(!NixCliEvaluator::source_snapshot_needs_materialization(
            &checkout,
            |_| false
        ));

        let prefetch = serde_json::json!({
            "hash": "sha256-abc",
            "storePath": "/nix/store/ffffffffffffffffffffffffffffffff-source"
        });
        let updated = NixCliEvaluator::apply_prefetch_snapshot(&snapshot, &prefetch, |path| {
            path == Path::new("/nix/store/ffffffffffffffffffffffffffffffff-source")
        })
        .expect("prefetch materialized snapshot");
        assert_eq!(
            updated.source_path,
            PathBuf::from("/nix/store/ffffffffffffffffffffffffffffffff-source")
        );
        assert!(updated.pinned);
        assert_eq!(updated.revision, "abc123");
        assert_eq!(updated.digest.as_deref(), Some("sha256-abc"));

        // A missing/invalid prefetch result must not replace a pinned snapshot.
        assert!(
            NixCliEvaluator::apply_prefetch_snapshot(&snapshot, &prefetch, |_| false).is_none()
        );
        assert!(NixCliEvaluator::apply_prefetch_snapshot(
            &snapshot,
            &serde_json::json!({"hash": "sha256-abc"}),
            |_| true
        )
        .is_none());
    }

    #[test]
    fn flake_meta_deserializes_peer_and_open_roles() {
        let json = r#"{"peerEndpoint":"nod-iroh:v1:ticket","nodeId":"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c","expectedCapabilities":["exec.build","exec.activate"],"roles":["k3s-control-plane","gpu-builder"],"tags":["rack","prod"]}"#;
        let meta = serde_json::from_str::<FlakeMeta>(json).unwrap();
        assert_eq!(meta.peer_endpoint, "nod-iroh:v1:ticket");
        assert!(meta.node_id.is_some());
        assert_eq!(meta.expected_capabilities.len(), 2);
        assert_eq!(meta.roles, vec!["k3s-control-plane", "gpu-builder"]);
        assert_eq!(meta.tags, vec!["rack", "prod"]);
    }

    #[test]
    fn flake_meta_tolerates_missing_optional_fields() {
        let json = r#"{"peerEndpoint":"jello-machine","roles":["desktop"]}"#;
        let meta = serde_json::from_str::<FlakeMeta>(json).unwrap();
        assert_eq!(meta.peer_endpoint, "jello-machine");
        assert_eq!(meta.roles, vec!["desktop"]);
        assert!(meta.tags.is_empty());
        assert!(meta.node_id.is_none());
    }

    #[test]
    fn flake_meta_parses_nix_module_host_metadata_with_null_node_build() {
        let metadata = include_str!("../../tests/fixtures/nod-module-host-metadata.json");
        let meta = serde_json::from_str::<FlakeMeta>(metadata).unwrap();
        let node = meta.nod.expect("nod config").node.expect("node config");
        assert_eq!(
            node.build,
            nod_domain::build::config::BuildConfig::default()
        );
        assert_eq!(node.artifacts.max_parallel_pulls, 4);
        assert!(node.identity_enabled());
    }

    #[test]
    fn discovery_meta_projection_guards_nod_without_build() {
        let expr = NixCliEvaluator::build_meta_expr(Path::new("/repo"), "device");
        assert!(
            expr.contains("nod = if x ? nod && x.nod ? build then x.nod else null;"),
            "projection must require build before emitting config.nod: {expr}"
        );
    }

    #[test]
    fn nix_escape_handles_quotes_backslashes_and_interpolation() {
        assert_eq!(NixCliEvaluator::nix_escape("plain-name"), "plain-name");
        assert_eq!(NixCliEvaluator::nix_escape("a\"b"), "a\\\"b");
        assert_eq!(NixCliEvaluator::nix_escape("a\\b"), "a\\\\b");
        assert_eq!(NixCliEvaluator::nix_escape("${x}"), "\\${x}");
        // Spaces need no escaping inside a Nix string literal.
        assert_eq!(
            NixCliEvaluator::nix_escape("host with spaces"),
            "host with spaces"
        );
    }

    #[test]
    fn canonical_flake_resolves_relative_to_absolute() {
        // Regression: `nod switch` defaults the flake path to `.`, which was
        // embedded verbatim as `import "."` and rejected by Lix with "string
        // '.' doesn't represent an absolute path".
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let abs = NixCliEvaluator::canonical_flake(Path::new(".")).unwrap();
        std::env::set_current_dir(cwd).unwrap();
        assert!(abs.is_absolute());
        assert_eq!(abs, dir.path().canonicalize().unwrap());
    }

    #[test]
    fn canonical_flake_errors_on_missing_root() {
        let missing = Path::new("/definitely/not/a/real/flake/dir");
        let err = NixCliEvaluator::canonical_flake(missing).unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
    }

    #[test]
    fn meta_eval_args_use_flake_ref_and_apply() {
        // The per-host metadata is reached via a flake reference with an
        // `--apply` field-extraction lambda (no `import`, no `--impure`),
        // which is pure-mode-safe and works for flakes without `default.nix`.
        let args =
            NixCliEvaluator::meta_eval_args("/etc/nixos#nixosConfigurations.yorke.config", "x: x");
        assert_eq!(args[0], "eval");
        assert!(args.iter().any(|a| a == "--json"));
        assert!(args.iter().any(|a| a == "--apply"));
        assert!(args.contains(&"x: x".to_string()));
        assert!(args.contains(&"/etc/nixos#nixosConfigurations.yorke.config".to_string()));
        // No `--impure` and no `--expr`-embedded `import` — pure-mode-safe.
        assert!(!args.iter().any(|a| a == "--impure"));
    }

    #[test]
    fn meta_expr_is_a_field_extraction_lambda_not_an_import() {
        // The meta expression is an `--apply` lambda, not a `let ... import
        // "<path>"` expression — `import` of a bare dir requires a
        // `default.nix` and is forbidden in pure mode, both of which break
        // flake-based discovery.
        let expr = NixCliEvaluator::build_meta_expr(Path::new("/tmp/my flake"), "edge\"host");
        assert!(expr.starts_with("x: let"), "must be a lambda, got: {expr}");
        assert!(!expr.contains("import "));
        assert!(!expr.contains("let x ="));
        assert!(expr.contains("else \"edge\\\"host\""));
    }

    #[test]
    fn meta_expr_terminates_every_binding_with_a_semicolon() {
        // Regression: Lix 2.95 (strict parser) requires the final attrset
        // binding to be terminated with `;` before the closing brace. The
        // generated meta expression used to end `nod = ... else null }` with
        // no semicolon, which evaluated on stock Nix but failed to parse on
        // Lix with "expecting ';' to end binding", skipping every host.
        let expr = NixCliEvaluator::build_meta_expr(Path::new("."), "rollins");
        // Any binding with a trailing `}` directly after a value (no `;`) is a
        // parse hazard under Lix. The whole expr is `... in { ... } ` and must
        // not contain `null }` or `] }` un-terminated patterns before the close.
        assert!(!expr.contains("null }"));
        assert!(!expr.contains("] }"));
        // The closing brace must come immediately after a `;`-terminated binding.
        let close_offset = expr.rfind('}').expect("expr closes with a brace");
        let before_close = &expr[..close_offset];
        assert!(
            before_close.trim_end().ends_with(';'),
            "the value before the closing brace must end with ';' (Lix 2.95 strict parser)"
        );
    }

    #[test]
    fn batch_meta_expr_is_well_formed_and_semicolon_terminated() {
        let expr = NixCliEvaluator::build_batch_meta_expr();
        assert!(expr.starts_with("configs: builtins.mapAttrs"));
        assert!(!expr.contains("null }"));
        assert!(!expr.contains("] }"));
    }

    #[test]
    fn failing_eval_spawn_yields_err_with_host_name() {
        let err = NixCliEvaluator::eval_meta(
            "atlas",
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "nix missing",
            )),
        )
        .unwrap_err();
        assert!(matches!(err, NodError::Evaluation { .. }));
        assert!(err.to_string().contains("atlas"));
    }

    #[test]
    fn failing_eval_exit_yields_err() {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 1")
            .status()
            .unwrap();
        let output = Output {
            status,
            stdout: Vec::new(),
            stderr: b"boom".to_vec(),
        };
        let err = NixCliEvaluator::eval_meta("atlas", Ok(output)).unwrap_err();
        assert!(matches!(err, NodError::Evaluation { .. }));
        assert!(err.to_string().contains("boom"));
    }

    #[test]
    fn unparseable_eval_json_yields_parse_failure() {
        let output = Output {
            status: std::process::ExitStatus::default(),
            stdout: b"not json".to_vec(),
            stderr: Vec::new(),
        };
        let err = NixCliEvaluator::eval_meta("atlas", Ok(output)).unwrap_err();
        assert!(matches!(err, NodError::Evaluation { .. }));
        assert!(err.to_string().contains("atlas"));
    }

    #[test]
    fn eval_meta_parses_valid_json() {
        let json = br#"{"peerEndpoint":"10.0.0.8","roles":["server"]}"#;
        let output = Output {
            status: std::process::ExitStatus::default(),
            stdout: json.to_vec(),
            stderr: Vec::new(),
        };
        let meta = NixCliEvaluator::eval_meta("atlas", Ok(output)).unwrap();
        assert_eq!(meta.peer_endpoint, "10.0.0.8");
        assert_eq!(meta.roles, vec!["server"]);
    }

    /// Builds a per-host metadata result from a JSON body so tests can exercise
    /// [`NixCliEvaluator::collect_hosts`] / [`NixCliEvaluator::resolve_hosts`]
    /// without a Nix subprocess (AC5 injectable seam).
    fn meta_ok(name: &str, endpoint: &str, role: &str) -> (String, Result<FlakeMeta, NodError>) {
        let json = format!(r#"{{"peerEndpoint":"{endpoint}","roles":["{role}"]}}"#);
        let meta = serde_json::from_str::<FlakeMeta>(&json).unwrap();
        (name.to_string(), Ok(meta))
    }

    fn meta_err(name: &str) -> (String, Result<FlakeMeta, NodError>) {
        (
            name.to_string(),
            Err(NodError::parse_failure(format!(
                "flake metadata JSON for host '{name}'"
            ))),
        )
    }

    #[test]
    fn collect_hosts_reads_availability_from_nod_config_and_defaults_always_on() {
        let flake_json = r#"{"peerEndpoint":"laptop","nod":{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"availability":"intermittent"}}"#;
        let meta = serde_json::from_str::<FlakeMeta>(flake_json).unwrap();
        let hosts = NixCliEvaluator::collect_hosts(vec![("laptop".to_string(), Ok(meta))]);
        let host = hosts[0].as_ref().unwrap();
        assert_eq!(
            host.availability(),
            nod_domain::config::HostAvailability::Intermittent
        );

        let legacy_json = r#"{"peerEndpoint":"server","nod":{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{}}}"#;
        let legacy = serde_json::from_str::<FlakeMeta>(legacy_json).unwrap();
        let hosts = NixCliEvaluator::collect_hosts(vec![("server".to_string(), Ok(legacy))]);
        assert_eq!(
            hosts[0].as_ref().unwrap().availability(),
            nod_domain::config::HostAvailability::AlwaysOn
        );
    }

    #[test]
    fn collect_hosts_carries_failures_alongside_entities() {
        let metas = vec![
            meta_ok("atlas", "10.0.0.8", "server"),
            meta_err("broken"),
            meta_ok("juno", "10.0.0.9", "desktop"),
        ];
        let results = NixCliEvaluator::collect_hosts(metas);
        assert_eq!(results.len(), 3);
        // Successful hosts materialize as entities (in order), the failure is
        // carried with the host name for the caller to handle.
        assert!(results[0].as_ref().unwrap().name == "atlas");
        assert!(matches!(&results[1], Err((name, _)) if name == "broken"));
        assert!(results[2].as_ref().unwrap().name == "juno");
        assert_eq!(results[0].as_ref().unwrap().roles, vec!["server"]);
    }

    #[test]
    fn resolve_hosts_degraded_skips_failing_host_and_keeps_successes() {
        let results = vec![
            Ok(HostEntity::new("atlas", "10.0.0.8", false)),
            Err((
                "broken".to_string(),
                NodError::parse_failure("flake metadata JSON for host 'broken'"),
            )),
            Ok(HostEntity::new("juno", "10.0.0.9", false)),
        ];
        let hosts = NixCliEvaluator::resolve_hosts(results, true).unwrap();
        // Failing host omitted; succeeding hosts returned.
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "atlas");
        assert_eq!(hosts[1].name, "juno");
    }

    #[test]
    fn resolve_hosts_strict_hard_fails_on_first_error_with_host() {
        let results = vec![
            Ok(HostEntity::new("atlas", "10.0.0.8", false)),
            Err((
                "broken".to_string(),
                NodError::parse_failure("flake metadata JSON for host 'broken'"),
            )),
            Ok(HostEntity::new("juno", "10.0.0.9", false)),
        ];
        let err = NixCliEvaluator::resolve_hosts(results, false).unwrap_err();
        assert!(err.to_string().contains("broken"));
    }

    #[test]
    fn resolve_hosts_degraded_all_success_returns_every_host() {
        let results = vec![
            Ok(HostEntity::new("atlas", "10.0.0.8", false)),
            Ok(HostEntity::new("juno", "10.0.0.9", false)),
        ];
        let hosts = NixCliEvaluator::resolve_hosts(results, true).unwrap();
        assert_eq!(hosts.len(), 2);
    }

    #[test]
    fn skip_warning_names_the_host_and_error() {
        let warning = NixCliEvaluator::skip_warning(
            "broken",
            &NodError::parse_failure("flake metadata JSON for host 'broken'"),
        );
        assert!(warning.starts_with("warning: skipping host '"));
        assert!(warning.contains("'broken'"));
        // Warning echoes the underlying per-host failure detail too (AC6).
        assert!(warning.contains("flake metadata JSON for host 'broken'"));
    }
}
