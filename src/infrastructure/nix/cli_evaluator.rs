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

use crate::domain::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
use crate::domain::config::NodConfig;
use crate::domain::errors::NodError;
use crate::domain::host::{BuilderHost, HostEntity, HostRole, TargetKind};
use crate::domain::ports::evaluator::EvaluatorPort;
use serde::Deserialize;

/// One entry of `nix build --dry-run --json` (ADR-047).
#[derive(Debug, Deserialize)]
struct BuildJsonEntry {
    #[serde(rename = "drvPath")]
    drv_path: String,
    outputs: BTreeMap<String, String>,
}

/// Parsed per-host flake metadata (`config.nod`) with graceful fallbacks
/// (ADR-004 tier 3). JSON keys are camelCase via serde renaming; the nested
/// `nod` object carries the whole module surface (ssh / build / rollout /
/// health / hooks) and is materialized onto the `HostEntity`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FlakeMeta {
    target_host: String,
    role: String,
    #[serde(default)]
    tags: Vec<String>,
    user: Option<String>,
    port: Option<u16>,
    #[serde(default)]
    target_type: Option<String>,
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
        let _ = flake_path; // kept for signature stability / escaping context
        let name = Self::nix_escape(name);
        format!(
            "x: {{ targetHost = if x ? nod && x.nod ? targetHost then x.nod.targetHost else (if x ? deployment && x.deployment ? targetHost then x.deployment.targetHost else (if x ? networking && x.networking ? hostName then x.networking.hostName else \"{name}\")); role = if x ? nod && x.nod ? role then x.nod.role else (if x ? deployment && x.deployment ? role then x.deployment.role else \"server\"); tags = if x ? nod && x.nod ? tags && builtins.isList x.nod.tags then map toString x.nod.tags else []; user = if x ? nod && x.nod ? ssh && x.nod.ssh ? user then x.nod.ssh.user else (if x ? nod && x.nod ? user then x.nod.user else null); port = if x ? nod && x.nod ? ssh && x.nod.ssh ? port && builtins.isInt x.nod.ssh.port then x.nod.ssh.port else (if x ? nod && x.nod ? port && builtins.isInt x.nod.port then x.nod.port else null); nod = if x ? nod then x.nod else null; }}",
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
                        HostEntity::new(&name, &meta.target_host, name == local_hostname);
                    entity.role = HostRole::parse(&meta.role);
                    entity.tags = meta.tags.clone();
                    if let Some(user) = meta.user {
                        entity.target_user = user;
                    }
                    if let Some(port) = meta.port {
                        entity.target_port = port;
                    }
                    // What there is to build, resolved by the same expressions that
                    // know whether a name is an inventory target or a host.
                    entity.closure_attr = meta.closure_attr.clone();
                    if let Some(tt) = &meta.target_type {
                        entity.target_kind = TargetKind::parse(tt);
                    }
                    // Materialize the full `config.nod` surface (tier 3) so
                    // downstream adapters read the granular
                    // ssh/build/rollout/health/hooks values.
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
        "configs: builtins.mapAttrs (name: host: let x = host.config; in { targetHost = if x ? nod && x.nod ? targetHost then x.nod.targetHost else (if x ? deployment && x.deployment ? targetHost then x.deployment.targetHost else (if x ? networking && x.networking ? hostName then x.networking.hostName else name)); role = if x ? nod && x.nod ? role then x.nod.role else (if x ? deployment && x.deployment ? role then x.deployment.role else \"server\"); tags = if x ? nod && x.nod ? tags && builtins.isList x.nod.tags then map toString x.nod.tags else []; user = if x ? nod && x.nod ? ssh && x.nod.ssh ? user then x.nod.ssh.user else (if x ? nod && x.nod ? user then x.nod.user else null); port = if x ? nod && x.nod ? ssh && x.nod.ssh ? port && builtins.isInt x.nod.ssh.port then x.nod.ssh.port else (if x ? nod && x.nod ? port && builtins.isInt x.nod.port then x.nod.port else null); closureAttr = \"#nixosConfigurations.${name}.config.system.build.toplevel\"; nod = if x ? nod then x.nod else null; }) configs"
    }

    /// Builds the single-batch `--apply` lambda that extracts metadata for
    /// universal nodTargets (ADR-026).
    fn build_batch_nod_targets_expr() -> &'static str {
        "targets: builtins.mapAttrs (name: t: let isDrv = builtins.isAttrs t && t ? type && t.type == \"derivation\"; meta = if isDrv then {} else t; in { targetHost = if meta ? targetHost then meta.targetHost else \"127.0.0.1\"; role = if meta ? role then meta.role else \"router\"; tags = if meta ? tags && builtins.isList meta.tags then map toString meta.tags else []; user = if meta ? user then meta.user else null; port = if meta ? port && builtins.isInt meta.port then meta.port else null; targetType = if meta ? targetType then meta.targetType else \"agentless\"; closureAttr = if isDrv then \"#nodTargets.${name}\" else if meta ? package then \"#nodTargets.${name}.package\" else null; nod = if meta ? nod then meta.nod else null; }) (if builtins.isAttrs targets then targets else {})"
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

    /// The argv of one batched, build-free resolution (ADR-047).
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

    /// The argv of one batched realization (ADR-047).
    fn realize_args(drvs: &[String], builder: Option<&BuilderHost>) -> Vec<String> {
        let mut args = vec!["--realise".to_string(), "--keep-going".to_string()];
        if let Some(builder) = builder {
            args.push("--option".to_string());
            args.push("builders".to_string());
            args.push(build_builder_uri(builder));
        }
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
        // broken host does not hide the closable rest, with the same bounded
        // fan-out ADR-024 uses for discovery fallback.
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
        builder: Option<&BuilderHost>,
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
                    }),
                })
                .collect());
        }

        let pb = Self::create_braille_spinner(&format!("Building {} closure(s)...", drvs.len()));
        let start = Instant::now();
        let args = Self::realize_args(&drvs, builder);
        let output = Command::new("nix-store").args(&args).output().await;
        pb.finish_and_clear();

        let output = output.map_err(|error| {
            NodError::evaluation(format!("failed to launch `nix-store --realise`: {error}"))
        })?;
        let invalid = Self::invalid_outputs(&outputs).await;
        let stderr = Self::stderr_tail(&output.stderr);

        let mut results = Vec::with_capacity(requests.len());
        for (request, outcome) in requests.iter().zip(resolved) {
            let target = request.target.clone();
            let result = match outcome {
                Err(error) => Err(error),
                Ok(declared) => {
                    if invalid.contains(&declared.out_path) {
                        let detail = if output.status.success() {
                            "the output is missing after `nix-store --realise`".to_string()
                        } else {
                            stderr.clone()
                        };
                        Err(NodError::build_failure(&target, detail))
                    } else {
                        Ok(RealizedClosure {
                            target: target.clone(),
                            path: declared.out_path,
                        })
                    }
                }
            };
            results.push(TargetResult { target, result });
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
        let canonical = Self::canonical_flake(flake_path)?;

        // A single target without a prior evaluation is one `nix build`: there
        // is nothing to batch, and a separate dry-run would only add an
        // evaluator warmup to a single-host switch.
        if let [request] = requests {
            if request.declared.is_none() {
                let target = request.target.clone();
                let result = self
                    .build_toplevel(
                        &canonical,
                        &request.target,
                        request.closure_attr.clone(),
                        builder,
                        verbose,
                    )
                    .await
                    .map(|path| RealizedClosure {
                        target: target.clone(),
                        path,
                    });
                return Ok(vec![TargetResult { target, result }]);
            }
        }

        self.realize_with_canonical(&canonical, requests, builder, verbose)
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

        // The attribute was resolved once, at discovery, by the expression that
        // knows whether a name is a host or an inventory target. A target
        // without one is never built: selection skips it by name, so reaching
        // this is a bug made audible rather than a failed `nix build`.
        let Some(attr) = closure_attr else {
            return Err(NodError::config(format!(
                "target '{host_name}' declares no closure to build: nod tracks its reachability, not a generation"
            )));
        };
        let canonical = Self::canonical_flake(flake_path)?;
        let flake_attr = Self::installable(&canonical, &attr);

        let start = Instant::now();

        // Remote build: compile the closure on the selected builder host over
        // the Nix `--builders` SSH transport (`ssh://<user>@<host>[:<port>]`).
        // A plain local build keeps the SSH-specific flags out of the vector.
        let mut args = vec![
            "build".to_string(),
            "--json".to_string(),
            flake_attr,
            "--no-link".to_string(),
        ];
        if let Some(builder) = builder {
            args.push("--option".to_string());
            args.push("builders".to_string());
            args.push(build_builder_uri(builder));
        }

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

/// Builds the Nix `--builders` SSH transport URI for a builder host
/// (`ssh://<user>@<target_host>`, appending `:<port>` when not 22).
fn build_builder_uri(b: &BuilderHost) -> String {
    let port = b.profile.port();
    let authority = if port == 22 {
        format!("{}@{}", b.profile.user(), b.target_host)
    } else {
        format!("{}@{}:{}", b.profile.user(), b.target_host, port)
    };
    format!("ssh://{}", authority)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::host::SshProfile;

    #[test]
    fn unit_struct_is_constructible_and_send_sync() {
        let evaluator = NixCliEvaluator::new();
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NixCliEvaluator>();
        let _ = evaluator;
    }

    #[test]
    fn flake_meta_deserializes_camel_case_fields() {
        let json = r#"{"targetHost":"10.0.0.8","role":"server","tags":["rack","prod"],"user":"root","port":2222}"#;
        let meta = serde_json::from_str::<FlakeMeta>(json).unwrap();
        assert_eq!(meta.target_host, "10.0.0.8");
        assert_eq!(meta.role, "server");
        assert_eq!(meta.tags, vec!["rack".to_string(), "prod".to_string()]);
        assert_eq!(meta.user, Some("root".to_string()));
        assert_eq!(meta.port, Some(2222));
    }

    #[test]
    fn flake_meta_tolerates_missing_optional_fields() {
        let json = r#"{"targetHost":"jello-machine","role":"desktop"}"#;
        let meta = serde_json::from_str::<FlakeMeta>(json).unwrap();
        assert_eq!(meta.target_host, "jello-machine");
        assert_eq!(meta.role, "desktop");
        assert!(meta.tags.is_empty());
        assert!(meta.user.is_none());
        assert!(meta.port.is_none());
    }

    #[test]
    fn builder_uri_defaults_to_root_user_and_no_port() {
        let host = HostEntity::new("atlas", "10.0.0.8", false);
        let builder = BuilderHost {
            target_host: host.target_host.clone(),
            profile: SshProfile::for_host(&host),
        };
        assert_eq!(build_builder_uri(&builder), "ssh://root@10.0.0.8");
    }

    #[test]
    fn builder_uri_appends_port_when_custom() {
        let builder = BuilderHost {
            target_host: "buildy".to_string(),
            profile: SshProfile::new("root", 2222),
        };
        assert_eq!(build_builder_uri(&builder), "ssh://root@buildy:2222");
    }

    #[test]
    fn builder_uri_custom_user_without_port() {
        let builder = BuilderHost {
            target_host: "atlas".to_string(),
            profile: SshProfile::new("deploy", 22),
        };
        assert_eq!(build_builder_uri(&builder), "ssh://deploy@atlas");
    }

    #[test]
    fn builder_uri_custom_user_and_port_combined() {
        let builder = BuilderHost {
            target_host: "buildy".to_string(),
            profile: SshProfile::new("deploy", 2200),
        };
        assert_eq!(build_builder_uri(&builder), "ssh://deploy@buildy:2200");
    }

    #[test]
    fn builder_uri_identity_uses_default_ssh_scheme() {
        // The identity-to-local path leaves the builder unset (flag-only
        // handling in the command); the URI form itself always carries a host.
        let builder = BuilderHost {
            target_host: "jello".to_string(),
            profile: SshProfile::for_host(&HostEntity::new("jello", "jello-machine", true)),
        };
        assert_eq!(build_builder_uri(&builder), "ssh://root@jello");
    }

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
    fn realize_args_use_keep_going_and_the_builder_option() {
        let builder = BuilderHost {
            target_host: "buildy".to_string(),
            profile: SshProfile::new("builder", 2222),
        };
        let args = NixCliEvaluator::realize_args(
            &[
                "/nix/store/a.drv".to_string(),
                "/nix/store/b.drv".to_string(),
            ],
            Some(&builder),
        );
        assert_eq!(args[0], "--realise");
        assert!(args.iter().any(|arg| arg == "--keep-going"));
        let option = args
            .iter()
            .position(|arg| arg == "--option")
            .expect("builder option");
        assert_eq!(args[option + 1], "builders");
        assert_eq!(args[option + 2], "ssh://builder@buildy:2222");
    }

    #[test]
    fn realize_args_without_a_builder_stay_local() {
        let args = NixCliEvaluator::realize_args(&["/nix/store/a.drv".to_string()], None);
        assert!(!args.iter().any(|arg| arg == "--option"));
        assert_eq!(args.last().map(String::as_str), Some("/nix/store/a.drv"));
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

        // The single-target compatibility path is one `nix build`, not a
        // resolve/render pair.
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
        assert!(expr.starts_with("x: {"), "must be a lambda, got: {expr}");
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
        let json = br#"{"targetHost":"10.0.0.8","role":"server"}"#;
        let output = Output {
            status: std::process::ExitStatus::default(),
            stdout: json.to_vec(),
            stderr: Vec::new(),
        };
        let meta = NixCliEvaluator::eval_meta("atlas", Ok(output)).unwrap();
        assert_eq!(meta.target_host, "10.0.0.8");
        assert_eq!(meta.role, "server");
    }

    /// Builds a per-host metadata result from a JSON body so tests can exercise
    /// [`NixCliEvaluator::collect_hosts`] / [`NixCliEvaluator::resolve_hosts`]
    /// without a Nix subprocess (AC5 injectable seam).
    fn meta_ok(name: &str, target: &str, role: &str) -> (String, Result<FlakeMeta, NodError>) {
        let json = format!(r#"{{"targetHost":"{target}","role":"{role}"}}"#);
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
        assert_eq!(results[0].as_ref().unwrap().role.to_str(), "server");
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
