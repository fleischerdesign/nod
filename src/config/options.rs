use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

use crate::domain::control::DEFAULT_DAEMON_SOCKET;

/// Log output format (always written to stderr).
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable text logs.
    Text,
    /// JSON lines.
    Json,
}

/// ANSI color policy for human output and logs.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorChoice {
    /// Color when stdout is a terminal and `NO_COLOR` is unset.
    Auto,
    /// Always color.
    Always,
    /// Never color.
    Never,
}

/// Common target-selection flags shared by the commands that scope a fleet:
/// a positional target plus `--tag`/`--role`/`--all` filters (DRY — these
/// were previously re-declared per command). Only the long flag forms live
/// here; `exec` keeps its own short forms (`-t`/`-r`/`-a`).
#[derive(clap::Args, Debug, Default)]
pub struct TargetArgs {
    /// Target host: 'local', a host name or glob (e.g. 'web-*'), or 'all'
    pub target: Option<String>,

    /// Filter the fleet to hosts carrying this tag
    #[arg(long, value_name = "TAG")]
    pub tag: Option<String>,

    /// Filter the fleet to hosts with this role (e.g. 'server')
    #[arg(long, value_name = "ROLE")]
    pub role: Option<String>,

    /// Target every host in the discovered fleet
    #[arg(long)]
    pub all: bool,
}

/// Reconciliation knobs shared by `nod sync` and `nod daemon` (ADR-028).
/// All fields are optional/value-source so CLI flags override node-config
/// `[gitops]` values while unset flags fall back to node config then defaults.
#[derive(clap::Args, Debug, Default)]
pub struct SyncArgs {
    /// Upstream Git remote name
    #[arg(long)]
    pub remote: Option<String>,

    /// Target Git branch
    #[arg(long)]
    pub branch: Option<String>,

    /// Target host (repeatable); the selection is the union of every scope
    #[arg(long = "target", value_name = "HOST")]
    pub targets: Vec<String>,

    /// Target every discovered host
    #[arg(long)]
    pub all: bool,

    /// Filter the fleet to hosts carrying this tag
    #[arg(long, value_name = "TAG")]
    pub tag: Option<String>,

    /// Filter the fleet to hosts with this role
    #[arg(long, value_name = "ROLE")]
    pub role: Option<String>,

    /// Reconciliation interval in seconds (minimum 15)
    #[arg(long)]
    pub interval: Option<u64>,

    /// Remote-head check interval in seconds; 0 disables the gate
    #[arg(long)]
    pub gate_interval: Option<u64>,

    /// First retry delay in seconds for a host that does not answer
    #[arg(long)]
    pub offline_backoff: Option<u64>,

    /// Ceiling in seconds for the offline retry delay
    #[arg(long)]
    pub offline_backoff_max: Option<u64>,

    /// Seconds offline after which a host is reported as gone; 0 disables it
    #[arg(long)]
    pub gone_after: Option<u64>,

    /// Random spread applied to the interval, in percent (0-50)
    #[arg(long)]
    pub jitter: Option<u8>,

    /// Directory holding the reconciler state document and lock.
    /// `NOD_STATE_DIR` is the environment fallback when the flag is omitted.
    #[arg(long, env = "NOD_STATE_DIR")]
    pub state_dir: Option<PathBuf>,

    /// Rollout strategy: all, canary or batch
    #[arg(long)]
    pub strategy: Option<String>,

    /// Wave size for the batch strategy
    #[arg(long)]
    pub batch_size: Option<usize>,

    /// Maximum in-flight hosts
    #[arg(long)]
    pub concurrency: Option<usize>,

    /// Build this target on a specific builder (`local` or a host name)
    #[arg(long, value_name = "BUILDER")]
    pub builder: Option<String>,

    /// Abort the rollout on the first failed host
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub fail_fast: Option<bool>,

    /// Leave an unhealthy host on its failed generation instead of rolling back
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub no_auto_rollback: Option<bool>,

    /// Seconds to hold the canary before promoting remaining waves
    #[arg(long, value_name = "SECS")]
    pub canary_hold_secs: Option<u64>,

    /// Require the canary host to be healthy before promoting remaining waves
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub require_canary_healthy: Option<bool>,

    /// Allow integrating a revision that is not a descendant of the applied one
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub allow_downgrade: Option<bool>,

    /// Require a verified signature on the integrated revision
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub require_signature: Option<bool>,

    /// Build and compare without activating
    #[arg(long)]
    pub dry_run: bool,

    /// Show what the activation would do per host (implies --dry-run)
    #[arg(long)]
    pub plan: bool,

    /// Deploy this host after every other target (repeatable)
    #[arg(long = "last-host", value_name = "HOST")]
    pub last_hosts: Vec<String>,

    /// Command run after each cycle with the report as JSON on stdin (repeatable)
    #[arg(long, value_name = "COMMAND")]
    pub notify: Vec<String>,
}

/// Shared arguments for `nod config set|add|override`.
#[derive(Args, Debug, Clone)]
pub struct ConfigIntentArgs {
    /// Option path (dotted with optional quoted segments)
    pub option: String,

    /// JSON literal value (for example true, 8080, "text", [...], {...})
    pub value: Option<String>,

    /// String literal value (alternative to the JSON positional)
    #[arg(long = "str", value_name = "VALUE")]
    pub str_value: Option<String>,

    /// Target system name (repeatable or multiple values); exclusive with selector flags
    #[arg(long = "on", value_name = "SYSTEM", num_args = 1.., action = clap::ArgAction::Append)]
    pub systems: Vec<String>,

    /// Select every host in the fleet inventory (selector stored as all)
    #[arg(long)]
    pub all: bool,

    /// Select hosts carrying this tag (selector stored as written)
    #[arg(long, value_name = "TAG")]
    pub tag: Option<String>,

    /// Select hosts with this role (selector stored as written)
    #[arg(long, value_name = "ROLE")]
    pub role: Option<String>,

    /// Freeze acknowledgment for collection override (see docs; distinct from config freeze)
    #[arg(long)]
    pub freeze: bool,

    /// Package attribute path (repeatable for add list of packages; resolved from system pkgs)
    #[arg(long = "package", value_name = "ATTR", action = clap::ArgAction::Append)]
    pub package: Vec<String>,

    /// Human reason for the change (required)
    #[arg(long, value_name = "TEXT")]
    pub reason: String,

    /// Explicit intent id (default is deterministic)
    #[arg(long, value_name = "ID")]
    pub id: Option<String>,

    /// List add order in 0..10000 (add on lists only)
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32))]
    pub order: Option<u32>,

    /// Prove and restore instead of keeping the staged change
    #[arg(long)]
    pub dry_run: bool,

    /// Flake root
    #[arg(long, default_value = ".")]
    pub flake: String,

    /// Surface id (omitted selects the registered surface)
    #[arg(long)]
    pub surface: Option<String>,

    /// Commit the kept proposal in the same invocation (two operations, two authorizations)
    #[arg(long)]
    pub commit: bool,

    /// Branch for --commit (omitted value creates nod/<12 hex digest>)
    #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
    pub branch: Option<String>,

    /// Include in-scope brings (CFG-4d)
    #[arg(long)]
    pub brings: bool,

    /// Opt-in counterfactual alternative comparison (requires --brings)
    #[arg(long = "compare-alternatives")]
    pub compare_alternatives: bool,
}

/// Subcommands under the existing `nod config` operational configuration command.
#[derive(Subcommand, Debug)]
pub enum ConfigCommands {
    /// Check configuration changes between a base revision and the candidate working tree (experimental, off by default)
    Check {
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Base Git revision (no implicit merge-base; default HEAD)
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// Restrict the explicit target system by name
        #[arg(long = "on", value_name = "SYSTEM")]
        system: Option<String>,
        /// Option path to check (repeatable; dotted with optional quoted segments)
        #[arg(long = "path", value_name = "OPTION")]
        paths: Vec<String>,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Include bounded redacted raw evaluator output
        #[arg(long)]
        raw: bool,
        /// Run full-depth proof (level 1 schema, three-way I3, level 4)
        #[arg(long)]
        full: bool,
        /// Include in-scope brings (requires --full; CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
    },
    /// Adopt a hand-owned effective value as a set intent (experimental, off by default)
    Adopt {
        /// Option path (dotted with optional quoted segments)
        option: String,
        /// Target system name (repeatable or multiple values); exclusive with selector flags
        #[arg(long = "on", value_name = "SYSTEM", num_args = 1.., action = clap::ArgAction::Append)]
        systems: Vec<String>,
        /// Select every host in the fleet inventory (selector stored as all)
        #[arg(long)]
        all: bool,
        /// Select hosts carrying this tag (selector stored as written)
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Select hosts with this role (selector stored as written)
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Commit the kept proposal in the same invocation (two operations, two authorizations)
        #[arg(long)]
        commit: bool,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
        /// Branch for --commit (omitted value creates nod/<12 hex digest>)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        branch: Option<String>,
    },
    /// Release hand definitions into an intent through a verified patch (experimental, off by default)
    Release {
        /// Intent ids to release
        #[arg(value_name = "ID", required = true, num_args = 1..)]
        ids: Vec<String>,
        /// Unified patch file modifying hand-owned tracked files
        #[arg(long, value_name = "FILE")]
        patch: String,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Commit the kept handover in the same invocation
        #[arg(long)]
        commit: bool,
    },
    /// Detach intents into hand Nix, optionally through a verified patch (experimental, off by default)
    Detach {
        /// Intent ids to detach
        #[arg(value_name = "ID", required = true, num_args = 1..)]
        ids: Vec<String>,
        /// Optional unified patch file adding hand definitions
        #[arg(long, value_name = "FILE")]
        patch: Option<String>,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Commit the kept handover in the same invocation
        #[arg(long)]
        commit: bool,
    },
    /// Propose a set intent for one option (experimental, off by default)
    Set {
        #[command(flatten)]
        args: ConfigIntentArgs,
    },
    /// Propose an add intent for a list or attrsOf option (experimental, off by default)
    Add {
        #[command(flatten)]
        args: ConfigIntentArgs,
    },
    /// Propose an override (mkForce) intent for one option (experimental, off by default)
    Override {
        #[command(flatten)]
        args: ConfigIntentArgs,
    },
    /// Propose an exclude-module intent for a repository or modulesPath module (experimental, off by default)
    ExcludeModule {
        /// Module path (repository-relative for repo_path, or relative to modulesPath)
        path: String,
        /// Treat the path as relative to modulesPath (string key)
        #[arg(long)]
        modules_path: bool,
        /// Target system name (repeatable); exclusive with selector flags
        #[arg(long = "on", value_name = "SYSTEM", num_args = 1.., action = clap::ArgAction::Append)]
        systems: Vec<String>,
        /// Select every host in the fleet inventory
        #[arg(long)]
        all: bool,
        /// Select hosts carrying this tag
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Select hosts with this role
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Confirm non-empty exclusion fallout
        #[arg(long)]
        confirm_fallout: bool,
        /// Explicit intent id (default is deterministic)
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Commit the kept proposal in the same invocation (two operations, two authorizations)
        #[arg(long)]
        commit: bool,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
        /// Branch for --commit (omitted value creates nod/<12 hex digest>)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        branch: Option<String>,
    },
    /// Propose a snapshot remove override (list elements or attrset keys) with freeze acknowledgment (experimental, off by default)
    Remove {
        /// Option path (dotted with optional quoted segments)
        option: String,
        /// JSON values to remove (list elements), or keys with --keys
        #[arg(value_name = "JSON", required = true, num_args = 1..)]
        values: Vec<String>,
        /// Treat positional values as attrset keys (raw or JSON strings)
        #[arg(long)]
        keys: bool,
        /// Target system name (repeatable); exclusive with selector flags
        #[arg(long = "on", value_name = "SYSTEM", num_args = 1.., action = clap::ArgAction::Append)]
        systems: Vec<String>,
        /// Select every host in the fleet inventory
        #[arg(long)]
        all: bool,
        /// Select hosts carrying this tag
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Select hosts with this role
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
        /// Freeze acknowledgment (required for remove)
        #[arg(long)]
        freeze: bool,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Explicit intent id (default is deterministic)
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Commit the kept proposal in the same invocation (two operations, two authorizations)
        #[arg(long)]
        commit: bool,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
        /// Branch for --commit (omitted value creates nod/<12 hex digest>)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        branch: Option<String>,
    },
    /// Re-resolve selector systems and recompute remove snapshots for existing intents (experimental, off by default)
    Refresh {
        /// Intent ids to refresh
        #[arg(value_name = "ID", required = true, num_args = 1..)]
        ids: Vec<String>,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
    },
    /// Retract an existing intent file by id (experimental, off by default)
    Retract {
        /// Intent id to delete
        id: String,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Commit the kept proposal in the same invocation (two operations, two authorizations)
        #[arg(long)]
        commit: bool,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
        /// Branch for --commit (omitted value creates nod/<12 hex digest>)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        branch: Option<String>,
    },
    /// Propose a change set from a JSON file (experimental, off by default)
    Propose {
        /// JSON file with a ConfigProposeInput object
        #[arg(long, value_name = "FILE")]
        file: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Commit the kept proposal in the same invocation (two operations, two authorizations)
        #[arg(long)]
        commit: bool,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
        /// Branch for --commit (omitted value creates nod/<12 hex digest>)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        branch: Option<String>,
    },
    /// Initialize the nod layout in an existing repository or verify anchor coverage (experimental, off by default)
    Init {
        /// Read-only verify mode: report coverage and inert proof
        #[arg(long)]
        verify: bool,
        /// Upgrade canonical loader v1 to v2 (writes only nod/loader.nix after equivalence proof)
        #[arg(long)]
        upgrade: bool,
        /// Base Git revision for --verify (default HEAD)
        #[arg(long)]
        base: Option<String>,
        /// Prove and restore instead of keeping the scaffold
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Commit a proved proposal or reprove the working tree (experimental, off by default)
    Commit {
        /// Proposal digest to commit (omitted uses the latest evidence record)
        #[arg(long, value_name = "DIGEST")]
        proposal: Option<String>,
        /// Target branch (omitted value creates nod/<12 hex digest>; omitted flag commits to the current branch)
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        branch: Option<String>,
        /// Commit subject (1..72 characters)
        #[arg(long, value_name = "TEXT")]
        message: Option<String>,
        /// Re-prove the working tree when no evidence record exists
        #[arg(long)]
        reprove: bool,
        /// Approval id bound to the proposal digest (for require_approval rules)
        #[arg(long, value_name = "ID")]
        approval: Option<String>,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Undo one intent-only commit through the proposal pipeline (experimental, off by default)
    Undo {
        /// Commit revision to undo (default HEAD)
        rev: Option<String>,
        /// Human reason for the change (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the staged change
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Include in-scope brings (CFG-4d)
        #[arg(long)]
        brings: bool,
        /// Opt-in counterfactual alternative comparison (requires --brings)
        #[arg(long = "compare-alternatives")]
        compare_alternatives: bool,
    },
    /// Prove a committed base-to-revision configuration change and write a deterministic gate record (experimental, off by default)
    Gate {
        /// Base Git revision (must be an ancestor of the revision)
        #[arg(long, value_name = "REV")]
        base: String,
        /// Revision to prove (default HEAD)
        #[arg(long, value_name = "REV")]
        revision: Option<String>,
        /// Accept cross-system references on this system (repeatable or multiple values)
        #[arg(long = "accept-cross-system", value_name = "SYSTEM", num_args = 1.., action = clap::ArgAction::Append)]
        accept_cross_system: Vec<String>,
        /// Accept drift findings on the revision
        #[arg(long)]
        accept_drift: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Export the intent set as frozen standalone Nix, read-only (experimental, off by default)
    Export {
        /// Render only this system
        #[arg(long, value_name = "SYSTEM")]
        system: Option<String>,
        /// Render only these intent ids (repeatable or multiple values)
        #[arg(long = "intent", value_name = "ID", num_args = 1.., action = clap::ArgAction::Append)]
        intents: Vec<String>,
        /// Write rendered Nix to a file (refused under nod/)
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Overwrite an existing output file
        #[arg(long)]
        force: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Freeze intents into a hand-owned standalone module (experimental, off by default)
    Freeze {
        /// Human reason for the freeze (required)
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Prove and restore instead of keeping the frozen module
        #[arg(long)]
        dry_run: bool,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Explain one exact option or value path on discovered systems (experimental, off by default)
    Explain {
        /// Option path (dotted with optional quoted segments)
        option: String,
        /// Flake root
        #[arg(long, default_value = ".")]
        flake: String,
        /// Optional base Git revision for paired states
        #[arg(long)]
        base: Option<String>,
        /// Restrict the detailed system report by name
        #[arg(long = "on", value_name = "SYSTEM")]
        system: Option<String>,
        /// Surface id (omitted selects the registered surface)
        #[arg(long)]
        surface: Option<String>,
        /// Include bounded redacted raw evaluator output
        #[arg(long)]
        raw: bool,
    },
}

#[derive(Parser, Debug)]
#[command(
    name = "nod",
    version,
    about = "Universal Nix Orchestration & Deployment Engine",
    long_about = "Universal, zero-config, high-performance Nix Flake deployment, orchestration, and monitoring engine."
)]
pub struct Cli {
    /// Enable verbose output with detailed build paths and metrics
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Quiet mode, suppress non-essential output
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Print exactly one JSON result envelope on stdout
    #[arg(long, global = true)]
    pub json: bool,

    /// Emit NDJSON stream lines with a final result envelope (streaming operations only)
    #[arg(long = "json-stream", global = true)]
    pub json_stream: bool,

    /// Log format written to stderr
    #[arg(long, value_enum, default_value = "text", global = true)]
    pub log_format: LogFormat,

    /// ANSI color policy
    #[arg(long, value_enum, default_value = "auto", global = true)]
    pub color: ColorChoice,

    /// Governance policy file (overrides [defaults].policy; env NOD_POLICY)
    #[arg(long, value_name = "PATH", global = true, env = "NOD_POLICY")]
    pub policy: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

/// Distributed build flags shared by `nod build`.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildDistributedArgs {
    /// Build a distribution graph across the configured builder pool
    #[arg(long)]
    pub distributed: bool,
    /// Preview the deterministic distributed build plan without building
    #[arg(long)]
    pub plan: bool,
    /// Read distributed build campaign status (all or --campaign)
    #[arg(long)]
    pub status: bool,
    /// Cancel a distributed build campaign (requires --campaign)
    #[arg(long)]
    pub cancel: bool,
    /// Campaign identifier for --distributed/--status/--cancel
    #[arg(long, value_name = "ID")]
    pub campaign: Option<String>,
    /// Explicit node configuration file for distributed build
    #[arg(long, value_name = "PATH")]
    pub node_config: Option<PathBuf>,
    /// Verification mode for distributed build (trusted-builder, content-addressed)
    #[arg(long, value_name = "MODE")]
    pub verification: Option<String>,
    /// Build adapter id for distributed plan preview (defaults to configured adapters)
    #[arg(long, value_name = "ID")]
    pub adapter: Option<String>,
    /// Builder pool selector (repeatable)
    #[arg(long = "pool", value_name = "SELECTOR")]
    pub pool: Vec<String>,
    /// Approval id for --cancel when policy requires approval
    #[arg(long, value_name = "ID")]
    pub approval_id: Option<String>,
    /// Cancellation reason for --cancel
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Rebuild and activate NixOS configurations (local or remote)
    Switch {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Preview the deployment plan without activating any host
        #[arg(long)]
        dry_run: bool,

        /// Maximum hosts deployed in-flight at once
        #[arg(long, value_name = "N", default_value = "4")]
        concurrency: usize,

        /// Rollout strategy: 'all', 'canary' or 'batch'
        #[arg(long, value_name = "STRATEGY", default_value = "batch")]
        strategy: String,

        /// Wave size for --strategy batch
        #[arg(long, value_name = "N", default_value = "0")]
        batch_size: usize,

        /// Abort the whole run on the first host failure
        #[arg(long)]
        fail_fast: bool,

        /// Attempt a rollback before failing a host
        #[arg(long)]
        auto_rollback: bool,

        /// Error mode: fail-fast (default) or continue-on-error
        #[arg(long, value_name = "MODE")]
        on_error: Option<String>,

        /// Deployment action: switch, boot or test
        #[arg(long, value_name = "ACTION", default_value = "switch")]
        action: String,

        /// Plan hash returned by `nod plan`; verified before deploying
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,

        /// Seconds to hold the canary before promoting remaining waves
        #[arg(long, value_name = "SECS", default_value_t = 0)]
        canary_hold_secs: u64,

        /// Require the canary host to be healthy before promoting remaining waves
        #[arg(long)]
        require_canary_healthy: bool,
    },

    /// Run `switch-to-configuration test` on one host or a fleet
    Test {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long)]
        flake: Option<PathBuf>,

        /// Maximum hosts processed in-flight at once
        #[arg(long, value_name = "N")]
        concurrency: Option<usize>,

        /// Rollout strategy: 'all', 'canary' or 'batch'
        #[arg(long, value_name = "STRATEGY")]
        strategy: Option<String>,

        /// Wave size for --strategy batch
        #[arg(long, value_name = "N")]
        batch_size: Option<usize>,

        /// Abort the whole run on the first host failure
        #[arg(long)]
        fail_fast: bool,

        /// Attempt a rollback before failing a host
        #[arg(long)]
        auto_rollback: bool,

        /// Plan hash returned by `nod plan`; verified before deploying
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,

        /// Seconds to hold the canary before promoting remaining waves
        #[arg(long, value_name = "SECS", default_value_t = 0)]
        canary_hold_secs: u64,

        /// Require the canary host to be healthy before promoting remaining waves
        #[arg(long)]
        require_canary_healthy: bool,
    },

    /// Run `switch-to-configuration boot` on one host or a fleet
    Boot {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long)]
        flake: Option<PathBuf>,

        /// Maximum hosts processed in-flight at once
        #[arg(long, value_name = "N")]
        concurrency: Option<usize>,

        /// Rollout strategy: 'all', 'canary' or 'batch'
        #[arg(long, value_name = "STRATEGY")]
        strategy: Option<String>,

        /// Wave size for --strategy batch
        #[arg(long, value_name = "N")]
        batch_size: Option<usize>,

        /// Abort the whole run on the first host failure
        #[arg(long)]
        fail_fast: bool,

        /// Attempt a rollback before failing a host
        #[arg(long)]
        auto_rollback: bool,

        /// Plan hash returned by `nod plan`; verified before deploying
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,

        /// Seconds to hold the canary before promoting remaining waves
        #[arg(long, value_name = "SECS", default_value_t = 0)]
        canary_hold_secs: u64,

        /// Require the canary host to be healthy before promoting remaining waves
        #[arg(long)]
        require_canary_healthy: bool,
    },

    /// Build a host or fleet's toplevel closure without transferring it
    Build {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long)]
        flake: Option<PathBuf>,

        /// Build through a configured fleet host (exactly one; flake `buildHost`
        /// default is the lower tier)
        #[arg(long, value_name = "HOST")]
        builder: Option<String>,

        /// Symlink the built closure to this path
        #[arg(long, value_name = "PATH")]
        out_link: Option<PathBuf>,

        /// Maximum hosts built in-flight at once
        #[arg(long, value_name = "N")]
        concurrency: Option<usize>,

        #[command(flatten)]
        distributed: BuildDistributedArgs,
    },

    /// Run strict repository quality gates (nixfmt + deadnix + statix)
    Check {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Run the stdio MCP server (ADR-049)
    Mcp {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Expose only read-only tools
        #[arg(long)]
        read_only: bool,
    },

    /// List the machine-facing capability catalog
    Capabilities,

    /// Create a single-use approval or approve a pending request (CLI-only)
    Approve {
        /// Capability to authorize (required unless --request is set)
        #[arg(long, value_name = "ID")]
        capability: Option<String>,

        /// Plan hash returned by a plan operation (not used for rollback_apply)
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Proposal digest to bind (alias of --plan-hash for config_commit)
        #[arg(
            long = "proposal-digest",
            value_name = "HEX",
            conflicts_with = "plan_hash"
        )]
        proposal_digest: Option<String>,

        /// Approval lifetime (for example 15m, 1h, 30s)
        #[arg(long, default_value = "15m", value_name = "DURATION")]
        ttl: String,

        /// Approve a pending request by id
        #[arg(long, value_name = "ID")]
        request: Option<String>,

        /// Path to the local daemon control socket
        #[arg(long)]
        socket: Option<String>,

        /// Legacy shared state directory (standalone fallback only)
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },

    /// List pending approval requests and recorded approvals (CLI-only)
    Approvals {
        /// Path to the local daemon control socket
        #[arg(long)]
        socket: Option<String>,

        /// Legacy shared state directory (standalone fallback only)
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },

    /// Manage per-agent credentials through the local daemon (CLI-only)
    Agent {
        #[command(subcommand)]
        command: AgentCommands,
    },

    /// Display live status matrix of all discovered NixOS hosts
    Status {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Customer-held authorization status, verification and local signing tools
    Authority {
        #[command(subcommand)]
        command: AuthorityCommands,
    },

    /// Generate package & systemd unit diff preview before switching
    ///
    /// See also: `plan` for the deployment actions, `drift` for live versus flake.
    Diff {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Preview the deployment plan for a target without activating it
    ///
    /// See also: `diff` for package and unit changes, `drift` for live versus flake.
    Plan {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Revert exactly one host to its previous NixOS profile generation
    ///
    /// Rollback is single-host: matching more than one host is rejected
    /// rather than silently operating on a subset of the fleet.
    Rollback {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,
    },

    /// Detect configuration drift between live closures and the flake
    ///
    /// See also: `diff` for the pre-switch preview, `plan` for deployment actions.
    Drift {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Inspect the coordinator worker status, nodes, desired-state queue and leases
    Coordinator {
        #[command(subcommand)]
        command: CoordinatorCommands,
    },

    /// Read the recorded deployment audit history
    Audit {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Narrow the audit to one host
        target: Option<String>,

        /// Cap the newest entries returned
        #[arg(long, value_name = "N")]
        limit: Option<usize>,

        /// Verify the daemon's tamper-evident audit log
        #[arg(long)]
        verify: bool,

        /// Path to the local daemon control socket (for --verify)
        #[arg(long)]
        socket: Option<String>,
    },

    /// Execute an argv-only `exec.command` capability across resolved target hosts
    Exec {
        /// Target host name or glob pattern
        target: Option<String>,

        /// Path to flake directory
        #[arg(short, long)]
        flake: Option<PathBuf>,

        /// Filter by tag
        #[arg(short, long)]
        tag: Option<String>,

        /// Filter by role
        #[arg(short, long)]
        role: Option<String>,

        /// Execute across all discovered hosts
        #[arg(short, long)]
        all: bool,

        /// Maximum concurrent remote executions
        #[arg(short, long)]
        concurrency: Option<usize>,

        /// Abort remaining executions on first failure
        #[arg(long)]
        fail_fast: bool,

        /// Approval id for a policy that requires approval for exec.command
        #[arg(long, value_name = "UUID")]
        approval_id: Option<String>,

        /// Command and trailing arguments to execute
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Launch interactive Ratatui TUI dashboard for fleet management
    Dashboard {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Inspect declared and locked flake inputs
    Inputs {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Inspect flake repository and lockfile metadata
    Metadata {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Update flake inputs and display revision deltas
    Update {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Specific input names to update (e.g. 'nixpkgs', 'nod')
        inputs: Vec<String>,
    },

    /// List installed NixOS profile generations across the fleet
    Generations {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Collect garbage and remove old generations across target hosts
    Gc {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Delete generations older than specified duration (e.g. '14d', '30d')
        #[arg(long, value_name = "AGE")]
        older_than: Option<String>,

        /// Retain at least N recent generations
        #[arg(long, value_name = "N")]
        keep: Option<usize>,

        /// Preview reclaimable space without deleting closures
        #[arg(long)]
        dry_run: bool,

        /// Maximum concurrent garbage collection runs
        #[arg(long, value_name = "N", default_value = "4")]
        concurrency: usize,
    },

    /// Pre-stage store closures on target hosts without activation
    Copy {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Destination store URI (for example an HTTP binary cache)
        #[arg(long, value_name = "URI")]
        to: Option<String>,

        /// Source store URI to copy closures from
        #[arg(long, value_name = "URI")]
        from: Option<String>,
    },

    /// Evaluate a Nix expression in the host configuration context
    Eval {
        /// Nix attribute expression to evaluate (e.g. 'services.nginx.enable')
        expr: String,

        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Output raw unquoted string representation
        #[arg(long)]
        raw: bool,
    },

    /// Inspect comprehensive configuration and live host diagnostics
    Info {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Reboot target hosts with rollout orchestration and recovery verification
    Reboot {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Rollout strategy: 'all', 'canary', or 'batch'
        #[arg(long, value_name = "STRATEGY", default_value = "batch")]
        strategy: String,

        /// Wave size for --strategy batch
        #[arg(long, value_name = "N", default_value = "1")]
        batch_size: usize,

        /// Maximum concurrent reboots per wave
        #[arg(long, value_name = "N", default_value = "4")]
        concurrency: usize,

        /// Do not wait for hosts to cycle and recover online
        #[arg(long)]
        no_wait: bool,

        /// Maximum seconds to wait for host recovery
        #[arg(long, value_name = "SECS", default_value = "180")]
        timeout: u64,
    },

    /// Manage host secrets (verification and rekeying)
    Secrets {
        #[command(subcommand)]
        command: SecretCommands,
    },

    /// Inspect and test provider executables (ADR-030)
    Provider {
        #[command(subcommand)]
        command: ProviderCommands,
    },

    /// Show the effective operational configuration and where it comes from
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommands>,

        /// Flake root
        #[arg(long)]
        flake: Option<String>,

        /// Configuration file
        #[arg(long)]
        config: Option<PathBuf>,

        /// State directory
        #[arg(long)]
        state_dir: Option<PathBuf>,

        /// Log level
        #[arg(long)]
        log: Option<String>,
    },

    /// Manage declared integrations (status, plan, apply, rollback, adopt, check)
    Integration {
        #[command(subcommand)]
        command: IntegrationCommands,
    },

    /// Manage Nix store operations (optimization and deduplication)
    Store {
        #[command(subcommand)]
        command: StoreCommands,
    },

    /// Manage binary cache operations (pushing closures)
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },

    /// Render fleet topology as a diagram (Mermaid, DOT/Graphviz, or JSON)
    Graph {
        /// Diagram format: 'mermaid', 'dot', or 'json'
        #[arg(long, default_value = "mermaid")]
        format: String,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Export fleet inventory to external tooling (Ansible, Prometheus, JSON)
    Export {
        /// Target export format: 'ansible', 'prometheus', or 'json'
        #[arg(value_name = "FORMAT")]
        format: String,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Scaffold a new Nix flake repository with nod configuration templates
    Init {
        /// Destination directory (default: current directory)
        dir: Option<String>,

        /// Template id or path: built-in 'minimal', 'fleet', 'server' or a template directory
        #[arg(long, default_value = "minimal")]
        template: String,

        /// Descriptive name for the fleet
        #[arg(long)]
        name: Option<String>,
    },

    /// Build a bootable installer ISO or disk image for a host
    Iso {
        /// Target host configuration (default: first discovered host)
        target: Option<String>,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Output format: 'iso', 'raw-efi', or 'qcow2'
        #[arg(long, default_value = "iso")]
        format: String,
    },

    /// Watch flake repository and trigger live preview rebuild and diff on file save
    Watch {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Polling interval in seconds
        #[arg(long, default_value = "2")]
        interval: u64,
    },

    /// Pull-based GitOps synchronization from upstream Git repository
    Sync {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        #[command(flatten)]
        sync: SyncArgs,

        /// Run a single reconciliation cycle and exit
        #[arg(long)]
        once: bool,

        /// Plan hash returned by `nod sync --dry-run`; verified before activating
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,

        /// Strict node configuration TOML file for GitOps defaults
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,

        #[command(subcommand)]
        command: Option<SyncCommand>,
    },

    /// Run as a background systemd GitOps reconciler daemon or control one
    Daemon {
        #[command(subcommand)]
        command: Option<DaemonCommands>,

        /// Custom path to flake root directory (optional for runtime-only nodes)
        #[arg(long)]
        flake: Option<String>,

        #[command(flatten)]
        sync: SyncArgs,

        /// Also reconcile the integrations declared in `[integrations.<name>]`
        #[arg(long)]
        reconcile_integrations: bool,

        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,

        /// Strict node configuration TOML file (capabilities, transport, state)
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,

        /// Path to the local daemon control socket
        #[arg(long, default_value = DEFAULT_DAEMON_SOCKET)]
        socket: String,

        /// Command invoked asynchronously with each event record JSON line on stdin
        #[arg(long, value_name = "COMMAND")]
        event_notify: Option<String>,
    },
}

/// Agent credential management subcommands (CLI-only).
#[derive(Subcommand, Debug)]
pub enum AgentCommands {
    /// Create a new agent credential and print its one-time token
    Add {
        /// Agent name ([a-z0-9][a-z0-9._-]{0,63})
        name: String,
        /// Bind the token to this OS user
        #[arg(long, value_name = "USER")]
        owner: Option<String>,
        /// Path to the local daemon control socket
        #[arg(long, default_value = DEFAULT_DAEMON_SOCKET)]
        socket: String,
    },
    /// List agent credentials (metadata only)
    List {
        /// Path to the local daemon control socket
        #[arg(long, default_value = DEFAULT_DAEMON_SOCKET)]
        socket: String,
    },
    /// Revoke an agent credential by name or id
    Revoke {
        /// Agent name or credential id
        name: String,
        /// Path to the local daemon control socket
        #[arg(long, default_value = DEFAULT_DAEMON_SOCKET)]
        socket: String,
    },
    /// Rotate an agent credential's token; the old token stops working immediately
    Rotate {
        /// Agent name
        name: String,
        /// Path to the local daemon control socket
        #[arg(long, default_value = DEFAULT_DAEMON_SOCKET)]
        socket: String,
    },
}

/// Customer-held authorization subcommands (`nod authority ...`).
#[derive(Subcommand, Debug)]
pub enum AuthorityCommands {
    /// Show local customer-held authorization status and release floor
    Status {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Explicit node configuration file
        #[arg(long)]
        node_config: Option<PathBuf>,
    },
    /// Verify a release authorization document without recording it
    Verify {
        /// Path to a release authorization JSON document
        #[arg(long)]
        document: PathBuf,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Explicit node configuration file
        #[arg(long)]
        node_config: Option<PathBuf>,
    },
    /// Create a customer authorization Ed25519 key pair (local, CLI-only)
    Keygen {
        /// Path for the private authorization key JSON file (created mode 0600)
        #[arg(long)]
        key_out: PathBuf,
        /// Path for the public key file (one hex line, mode 0644)
        #[arg(long)]
        public_key_out: PathBuf,
        /// Optional human label stored in the private key file
        #[arg(long)]
        label: Option<String>,
    },
    /// Sign a verified builder release statement into a release authorization
    Sign {
        /// Path to a builder-signed release statement JSON document
        #[arg(long)]
        statement: PathBuf,
        /// Path to the private authorization key JSON file
        #[arg(long)]
        key: PathBuf,
        /// Locally pinned builder public key (64 lowercase hex, repeatable)
        #[arg(long = "builder-key", required = true)]
        builder_keys: Vec<String>,
        /// Customer-controlled release number (strictly increasing)
        #[arg(long)]
        release: u64,
        /// Authorization validity in days (1..=365, default 30)
        #[arg(long, default_value_t = 30)]
        valid_days: u32,
        /// Expected offline window in days; validity shorter than this is refused
        #[arg(long)]
        expected_offline_days: Option<u32>,
        /// Optional authorization id (generated when omitted)
        #[arg(long)]
        authorization_id: Option<String>,
        /// Path for the signed authorization JSON document
        #[arg(long)]
        out: Option<PathBuf>,
        /// Confirm signing without an interactive terminal prompt
        #[arg(long)]
        yes: bool,
    },
    /// Sign a local builder statement draft (test/operator helper, CLI-only)
    StatementSign {
        /// Path to an unsigned builder statement JSON draft
        #[arg(long)]
        draft: PathBuf,
        /// Path to the builder private key JSON file
        #[arg(long)]
        key: PathBuf,
        /// Path for the signed statement JSON document
        #[arg(long)]
        out: PathBuf,
    },
}

/// Shared endpoint options for daemon control subcommands.
#[derive(clap::Args, Debug, Clone)]
pub struct DaemonEndpointArgs {
    /// Target a fleet host instead of the local daemon
    #[arg(long, value_name = "HOST")]
    pub host: Option<String>,

    /// Path to the daemon control socket (defaults to the host's configured socket)
    #[arg(long)]
    pub socket: Option<String>,

    /// Custom path to flake root directory (used to resolve remote hosts)
    #[arg(long, default_value = ".")]
    pub flake: String,
}

/// Output format for `nod daemon metrics`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonMetricsFormat {
    /// Prometheus text exposition format.
    Prometheus,
    /// JSON success envelope.
    Json,
}

/// Coordinator worker observation subcommands.
#[derive(Subcommand, Debug)]
pub enum CoordinatorCommands {
    /// Show the complete coordinator snapshot
    Status {
        /// Coordinator state directory (defaults to NOD_STATE_DIR)
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// List registered coordinator nodes
    Nodes {
        /// Filter by tenant binding
        #[arg(long)]
        tenant: Option<String>,
        /// Filter by online state
        #[arg(long)]
        online: Option<bool>,
        /// Coordinator state directory (defaults to NOD_STATE_DIR)
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// List desired-state offline queue entries
    Queue {
        /// Filter by target node id (64 lowercase hex)
        #[arg(long)]
        node_id: Option<String>,
        /// Filter by queue state (pending, acked, failed)
        #[arg(long)]
        state: Option<String>,
        /// Coordinator state directory (defaults to NOD_STATE_DIR)
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// List tracked authority lease records
    Leases {
        /// Filter by target node id (64 lowercase hex)
        #[arg(long)]
        node_id: Option<String>,
        /// Filter by lease state
        #[arg(long)]
        state: Option<String>,
        /// Coordinator state directory (defaults to NOD_STATE_DIR)
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// Remote device enrollment status, tokens and device acceptance
    Enrollment {
        #[command(subcommand)]
        command: EnrollmentCommands,
    },
}

impl CoordinatorCommands {
    /// Optional state directory override for this subcommand.
    pub fn state_dir(&self) -> Option<&PathBuf> {
        match self {
            CoordinatorCommands::Status { state_dir }
            | CoordinatorCommands::Nodes { state_dir, .. }
            | CoordinatorCommands::Queue { state_dir, .. }
            | CoordinatorCommands::Leases { state_dir, .. } => state_dir.as_ref(),
            CoordinatorCommands::Enrollment { command } => command.common().state_dir.as_ref(),
        }
    }
}

/// Shared `nod coordinator enrollment` flags.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct EnrollmentCommonArgs {
    /// Coordinator state directory (defaults to NOD_STATE_DIR)
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    /// Explicit node configuration file (defaults to NOD_NODE_CONFIG or /etc/nod/node.toml)
    #[arg(long)]
    pub node_config: Option<PathBuf>,
}

/// Token kind CLI value (`single-device` maps to `single_device`).
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentTokenKindArg {
    /// Single-device token (activates immediately unless re-enrollment)
    SingleDevice,
    /// Batch token (devices remain pending until accepted)
    Batch,
}

/// `nod coordinator enrollment` subcommands.
#[derive(Subcommand, Debug)]
pub enum EnrollmentCommands {
    /// Show coordinator enrollment status and metrics
    Status {
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
    /// Enrollment token commands
    Token {
        #[command(subcommand)]
        command: EnrollmentTokenCommands,
    },
    /// Enrollment device commands
    Device {
        #[command(subcommand)]
        command: EnrollmentDeviceCommands,
    },
}

impl EnrollmentCommands {
    /// Shared flags for this enrollment subcommand.
    pub fn common(&self) -> &EnrollmentCommonArgs {
        match self {
            EnrollmentCommands::Status { common } => common,
            EnrollmentCommands::Token { command } => command.common(),
            EnrollmentCommands::Device { command } => command.common(),
        }
    }
}

/// `nod coordinator enrollment token` subcommands.
#[derive(Subcommand, Debug)]
pub enum EnrollmentTokenCommands {
    /// Issue a signed enrollment token (credential printed or written once)
    Issue {
        /// Token kind (`single-device` or `batch`)
        #[arg(long, value_enum)]
        kind: EnrollmentTokenKindArg,
        /// Bind the token to a hostname
        #[arg(long)]
        host: Option<String>,
        /// Re-enrollment target active old node id (requires --host and single-device)
        #[arg(long)]
        replace_node_id: Option<String>,
        /// Maximum uses (required for batch 1..=1000; single-device is fixed to 1)
        #[arg(long)]
        max_uses: Option<u32>,
        /// Token lifetime in seconds (default 86400, bounds 300..=2592000)
        #[arg(long)]
        ttl_secs: Option<u64>,
        /// Write the token exclusively to PATH (mode 0600; refuses symlinks/existing)
        #[arg(long)]
        token_out: Option<PathBuf>,
        /// Approval id for a policy that requires approval
        #[arg(long)]
        approval_id: Option<String>,
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
    /// List token metadata (never credentials, signatures or nonces)
    List {
        /// Filter by token state (active, revoked, expired, all; default all)
        #[arg(long)]
        state: Option<String>,
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
    /// Revoke an enrollment token idempotently
    Revoke {
        /// Token id
        token_id: String,
        /// Optional revocation reason
        #[arg(long)]
        reason: Option<String>,
        /// Approval id for a policy that requires approval
        #[arg(long)]
        approval_id: Option<String>,
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
}

impl EnrollmentTokenCommands {
    /// Shared flags for this token subcommand.
    pub fn common(&self) -> &EnrollmentCommonArgs {
        match self {
            EnrollmentTokenCommands::Issue { common, .. }
            | EnrollmentTokenCommands::List { common, .. }
            | EnrollmentTokenCommands::Revoke { common, .. } => common,
        }
    }
}

/// `nod coordinator enrollment device` subcommands.
#[derive(Subcommand, Debug)]
pub enum EnrollmentDeviceCommands {
    /// List enrollment devices (default pending, cleanup applied first)
    List {
        /// Filter by device state (pending, active, rejected, expired, revoked, all)
        #[arg(long)]
        state: Option<String>,
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
    /// Accept a pending device by node id
    Accept {
        /// Pending device node id (64 lowercase hex)
        node_id: String,
        /// Hostname to assign (must match the token binding for re-enrollment)
        #[arg(long)]
        hostname: Option<String>,
        /// Existing profile/configuration reference
        #[arg(long)]
        profile: Option<String>,
        /// Approval id for a policy that requires approval
        #[arg(long)]
        approval_id: Option<String>,
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
    /// Reject a pending device by node id
    Reject {
        /// Pending device node id (64 lowercase hex)
        node_id: String,
        /// Optional rejection reason
        #[arg(long)]
        reason: Option<String>,
        /// Approval id for a policy that requires approval
        #[arg(long)]
        approval_id: Option<String>,
        #[command(flatten)]
        common: EnrollmentCommonArgs,
    },
}

impl EnrollmentDeviceCommands {
    /// Shared flags for this device subcommand.
    pub fn common(&self) -> &EnrollmentCommonArgs {
        match self {
            EnrollmentDeviceCommands::List { common, .. }
            | EnrollmentDeviceCommands::Accept { common, .. }
            | EnrollmentDeviceCommands::Reject { common, .. } => common,
        }
    }
}

/// Daemon control subcommands.
#[derive(Subcommand, Debug)]
pub enum DaemonCommands {
    /// Show the runtime snapshot of a daemon
    Status {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,

        /// Query every discovered fleet host concurrently
        #[arg(long)]
        all: bool,
    },
    /// Show daemon runtime counters and gauges
    Metrics {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,

        /// Output format: prometheus or json
        #[arg(long, value_enum, default_value = "prometheus")]
        format: DaemonMetricsFormat,
    },
    /// Report declared daemon ownership scopes and conflicts
    Ownership {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,
    },
    /// Read or follow the daemon event stream
    Events {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,

        /// Return records after this cursor
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,

        /// Return the last N records (mutually exclusive with --after)
        #[arg(long, value_name = "N")]
        tail: Option<u32>,

        /// Maximum records to return (default 100, max 1000)
        #[arg(long, value_name = "N")]
        limit: Option<u32>,

        /// Follow live events (CLI-only streaming mode)
        #[arg(long)]
        follow: bool,
    },
    /// Trigger a reconciliation sweep now or queue it behind the active activity
    Trigger {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,
    },
    /// Pause new sweeps and provider runs
    Pause {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,
    },
    /// Resume paused scheduling
    Resume {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,
    },
    /// Reload providers and the fleet declaration
    Reload {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,
    },
    /// Drain the daemon and stop it after the active activity finishes
    Drain {
        #[command(flatten)]
        endpoint: DaemonEndpointArgs,
    },
}

impl DaemonCommands {
    /// Flake root supplied on the subcommand, when applicable.
    pub fn flake(&self) -> Option<&str> {
        match self {
            DaemonCommands::Status { endpoint, .. }
            | DaemonCommands::Metrics { endpoint, .. }
            | DaemonCommands::Ownership { endpoint }
            | DaemonCommands::Events { endpoint, .. }
            | DaemonCommands::Trigger { endpoint }
            | DaemonCommands::Pause { endpoint }
            | DaemonCommands::Resume { endpoint }
            | DaemonCommands::Reload { endpoint }
            | DaemonCommands::Drain { endpoint } => Some(&endpoint.flake),
        }
    }
}

/// Read-only views of the reconciler, grouped under `nod sync`.
#[derive(Subcommand, Debug)]
pub enum SyncCommand {
    /// Show the reconciler's view: revisions, stored state and optional drift
    Status {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Compare every selected host's declared closure (never builds)
        #[arg(long)]
        drift: bool,

        /// Skip the remote-head check (remote_revision and behind become null)
        #[arg(long)]
        offline: bool,
    },
    /// Show the local target-side pull permit queue and latest result
    PullStatus,
    /// Converge hosts and rollout-coupled integrations to the previous verified revision
    Rollback {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Preview the rollback plan and hash without converging
        #[arg(long)]
        dry_run: bool,

        /// Plan hash returned by `nod sync rollback --dry-run`
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum StoreCommands {
    /// Deduplicate identical files in the Nix store via hardlinks
    Optimize {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Push built system closures to a remote binary cache
    Push {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Destination binary cache URI (for example s3://cache or https://cache.example.com)
        #[arg(long)]
        cache: Option<String>,

        /// Maximum concurrent uploads
        #[arg(long, default_value = "4")]
        concurrency: usize,

        /// Preview cache push operations without uploading
        #[arg(long)]
        dry_run: bool,
    },
    /// Pull and verify a Nix store closure path-by-path over Iroh
    Pull {
        /// Root store path to materialize (its reference closure is pulled)
        #[arg(long, value_name = "STORE_PATH")]
        root: String,

        /// Ordered source `<node-id>=<ticket>` (repeatable)
        #[arg(long = "source", value_name = "NODE_ID=TICKET", action = clap::ArgAction::Append)]
        sources: Vec<String>,

        /// Expected closure digest (64 lowercase hex BLAKE3)
        #[arg(long)]
        closure_digest: Option<String>,

        /// Idempotency key for safe retries
        #[arg(long)]
        idempotency_key: Option<String>,

        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Strict node configuration TOML file (store, identity, transport)
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Publish explicit Nix store roots for path-by-path serving
    Serve {
        /// Explicit Nix store root to publish (repeatable)
        #[arg(long = "root", value_name = "STORE_PATH")]
        roots: Vec<String>,

        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Strict node configuration TOML file (store, identity, transport)
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum CacheCommands {
    /// Report cache namespace status, quotas and usage metrics
    Status {
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Push Nix store paths or closures into the cache
    Push {
        /// Nix store path to push (repeatable)
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Push each path's full reference closure
        #[arg(long)]
        closure: bool,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Verify cache manifests, chunks and HTTP variants
    Verify {
        /// Optional store path subset (repeatable; empty = all)
        #[arg(long = "path", value_name = "PATH")]
        store_paths: Vec<String>,
        /// Skip verification of cached HTTP variants
        #[arg(long)]
        skip_variants: bool,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Non-destructively scrub cache manifests, chunks, variants and object/index consistency
    Scrub {
        /// Scrub arguments (--path PATH repeatable, --skip-variants, --namespace NAME, --flake PATH, --node-config PATH)
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Repair cache integrity issues, quarantining corrupt objects or marking paths unavailable
    Repair {
        /// Repair arguments (--path PATH repeatable, --skip-variants, --dry-run, --namespace NAME, --approval-id ID, --flake PATH, --node-config PATH)
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Plan or execute closure-aware cache garbage collection
    Gc {
        /// Compute the GC plan without deleting metadata/objects
        #[arg(long)]
        dry_run: bool,
        /// Grace period override in seconds
        #[arg(long)]
        grace_secs: Option<u64>,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Pin a cached store path or closure against GC
    Pin {
        /// Nix store path to pin
        #[arg(long = "path", value_name = "PATH")]
        store_path: String,
        /// Pin only the path instead of its reference closure
        #[arg(long)]
        no_closure: bool,
        /// Owner label (defaults to the actor)
        #[arg(long)]
        owner: Option<String>,
        /// Pin kind: manual, generation, rollout or desired_state
        #[arg(long, default_value = "manual")]
        kind: String,
        /// Optional TTL in seconds
        #[arg(long)]
        ttl_secs: Option<u64>,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Remove cache pins by id, path or owner
    Unpin {
        /// Pin id to remove (repeatable)
        #[arg(long = "id", value_name = "UUID")]
        ids: Vec<uuid::Uuid>,
        /// Remove pins for this store path
        #[arg(long = "path", value_name = "PATH")]
        store_path: Option<String>,
        /// Remove pins owned by this owner
        #[arg(long)]
        owner: Option<String>,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Export namespace metadata, manifests, chunks and variants
    Export {
        /// Destination directory
        #[arg(long, value_name = "DIR")]
        destination: PathBuf,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Delete cached paths or an entire namespace with tombstones
    Delete {
        /// Nix store path to delete (repeatable)
        #[arg(long = "path", value_name = "PATH")]
        store_paths: Vec<String>,
        /// Delete the entire namespace
        #[arg(long)]
        namespace_delete: bool,
        /// Safe deletion reason recorded in tombstones
        #[arg(long, default_value = "delete")]
        reason: String,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Rebuild the embedded cache metadata index from stored objects
    RebuildIndex {
        /// Reset namespace index entries before repopulating
        #[arg(long)]
        reset: bool,
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// List configured trusted cache peers, grants, availability and tier status
    Peers {
        /// Namespace (defaults to the configured namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Strict node configuration TOML file
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
    /// Fetch and import a cached store path or closure over Iroh/upstream
    Fetch {
        /// Fetch arguments (--path PATH, --deriver DRV, --no-closure, --namespace NAME, --approval-id ID, --flake PATH, --node-config PATH)
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Explicitly prefetch store paths or closures into the local store or Tier 1b peer cache
    Prefetch {
        /// Prefetch arguments (--path PATH repeatable, --target store|tier1b, --no-closure, --namespace NAME, --approval-id ID, --flake PATH, --node-config PATH)
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Manage cache signing keys (status|rotate|retire|revoke)
    Keys {
        /// Keys arguments (status|rotate|retire|revoke with --new-key/--key/--public-key/--reason/--namespace/--approval-id/--flake/--node-config)
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    /// Expose explicitly named cached artifacts or blob hashes for serving
    Serve {
        /// Cached artifact id to expose (repeatable)
        #[arg(long = "artifact-id", value_name = "ID")]
        artifact_ids: Vec<String>,

        /// Cached blob hash to expose (repeatable)
        #[arg(long = "hash", value_name = "HEX")]
        hashes: Vec<String>,

        /// Approval id when policy requires one
        #[arg(long)]
        approval_id: Option<String>,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Strict node configuration TOML file (artifacts, identity, transport)
        #[arg(long, value_name = "PATH")]
        node_config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProviderCommands {
    /// List provider adapter manifests without executing them
    List {
        /// Directory whose subdirectories contain a provider.json
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Print the provider adapter's handshake
    Inspect {
        /// Path to the provider executable
        command: PathBuf,
    },
    /// Print the provider adapter's settings schema
    Schema {
        /// Path to the provider executable
        command: PathBuf,
    },
    /// Run the provider adapter protocol conformance checks
    Test {
        /// Path to the provider executable
        command: PathBuf,
        /// JSON file with the provider settings
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Also run the write conformance in the provider's declared sandbox
        #[arg(long)]
        write: bool,
        /// Environment variable the provider adapter inherits (repeatable)
        #[arg(long)]
        env: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum IntegrationCommands {
    /// Show a read-only summary of every declared integration
    Status {
        /// Integration name (default: every declared integration)
        integration: Option<String>,
        /// Directory holding the reconciler state
        #[arg(long, default_value = "/var/lib/nod", env = "NOD_STATE_DIR")]
        state_dir: PathBuf,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Observe and plan one integration without applying changes
    Plan {
        /// Integration name declared in the fleet (flake `nod` output or `.nod.toml`)
        integration: Option<String>,
        /// Provider adapter executable (overrides the configured command)
        #[arg(long)]
        command: Option<PathBuf>,
        /// JSON file with the provider settings (overrides the configured ones)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Desired state: an array or an object with a `resources` array
        #[arg(long)]
        desired: Option<PathBuf>,
        /// Glob pattern on resource ids that must never be deleted (repeatable;
        /// adds to the declared list, never replaces it)
        #[arg(long)]
        protect: Vec<String>,
        /// Maximum deletions in this run; can only lower the declared cap
        #[arg(long)]
        max_deletions: Option<usize>,
        /// Environment variable the provider inherits (repeatable; adds to the
        /// declared list)
        #[arg(long)]
        env: Vec<String>,
        /// Directory holding the reconciler state (plan records)
        #[arg(long, default_value = "/var/lib/nod", env = "NOD_STATE_DIR")]
        state_dir: PathBuf,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Observe, plan and apply one integration
    Apply {
        /// Integration name declared in the fleet (flake `nod` output or `.nod.toml`)
        integration: Option<String>,
        /// Provider adapter executable (overrides the configured command)
        #[arg(long)]
        command: Option<PathBuf>,
        /// JSON file with the provider settings (overrides the configured ones)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Desired state: an array or an object with a `resources` array
        #[arg(long)]
        desired: Option<PathBuf>,
        /// Plan hash returned by an integration plan; verified before writing
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,
        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,
        /// Glob pattern on resource ids that must never be deleted (repeatable;
        /// adds to the declared list, never replaces it)
        #[arg(long)]
        protect: Vec<String>,
        /// Maximum deletions in this run; can only lower the declared cap
        #[arg(long)]
        max_deletions: Option<usize>,
        /// Environment variable the provider inherits (repeatable; adds to the
        /// declared list)
        #[arg(long)]
        env: Vec<String>,
        /// Directory holding the reconciler state (plan records)
        #[arg(long, default_value = "/var/lib/nod", env = "NOD_STATE_DIR")]
        state_dir: PathBuf,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Undo the last recorded plan for one integration
    Rollback {
        /// Integration name declared in the fleet
        integration: String,
        /// Provider adapter executable (overrides the configured command)
        #[arg(long)]
        command: Option<PathBuf>,
        /// JSON file with the provider settings (overrides the configured ones)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Approval id for a policy that requires approval
        #[arg(long, value_name = "ID")]
        approval_id: Option<String>,
        /// Environment variable the provider inherits (repeatable)
        #[arg(long)]
        env: Vec<String>,
        /// Directory holding the reconciler state (plan records)
        #[arg(long, default_value = "/var/lib/nod", env = "NOD_STATE_DIR")]
        state_dir: PathBuf,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Take ownership of resources that already match the declaration
    Adopt {
        /// Integration name declared in the fleet (flake `nod` output or `.nod.toml`)
        integration: Option<String>,
        /// Provider adapter executable (overrides the configured command)
        #[arg(long)]
        command: Option<PathBuf>,
        /// JSON file with the provider settings (overrides the configured ones)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Desired state: an array or an object with a `resources` array
        #[arg(long)]
        desired: Option<PathBuf>,
        /// Take over a conflicting resource by id (repeatable; only declared ids)
        #[arg(long)]
        force: Vec<String>,
        /// Write the marker; without it the run only reports
        #[arg(long)]
        apply: bool,
        /// Environment variable the provider inherits (repeatable)
        #[arg(long)]
        env: Vec<String>,
        /// Directory holding the reconciler state (ownership record)
        #[arg(long, default_value = "/var/lib/nod", env = "NOD_STATE_DIR")]
        state_dir: PathBuf,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Check declarations, handshake, settings, desired state and env offline
    Check {
        /// Integration name (default: every declared integration)
        integration: Option<String>,
        /// Provider adapter executable (overrides the configured command)
        #[arg(long)]
        command: Option<PathBuf>,
        /// JSON file with the provider settings (overrides the configured ones)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Desired state: an array or an object with a `resources` array
        #[arg(long)]
        desired: Option<PathBuf>,
        /// Environment variable the provider inherits (repeatable)
        #[arg(long)]
        env: Vec<String>,
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
        /// Configuration file to read instead of discovering `.nod.toml`
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SecretCommands {
    /// Verify that declared secrets for target hosts are valid and decryptable
    Check {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
    },

    /// Re-encrypt secrets across target hosts with updated recipient keys
    Rekey {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Preview rekey actions without modifying files
        #[arg(long)]
        dry_run: bool,

        /// Bypass creation of .bak backup files
        #[arg(long)]
        no_backup: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_switch_target_tag_role_and_all() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "switch",
            "atlas",
            "--flake",
            "/tmp/flake",
            "--tag",
            "server",
            "--role",
            "desktop",
            "--all",
        ])
        .expect("valid switch invocation should parse");
        match cli.command {
            Commands::Switch {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                dry_run,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                on_error,
                action,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(flake, "/tmp/flake");
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("desktop".to_string()));
                assert!(all);
                assert!(!dry_run);
                assert_eq!(concurrency, 4);
                assert_eq!(strategy, "batch");
                assert_eq!(batch_size, 0);
                assert!(!fail_fast);
                assert!(!auto_rollback);
                assert_eq!(on_error, None);
                assert_eq!(action, "switch");
            }
            _ => panic!("expected a switch command"),
        }
    }

    #[test]
    fn parses_switch_with_no_target_declines_all() {
        let cli = Cli::parse_from(vec!["nod", "switch"]);
        match cli.command {
            Commands::Switch {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                dry_run,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                on_error,
                action,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert_eq!(target, None);
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!all);
                let _ = (
                    flake,
                    dry_run,
                    concurrency,
                    strategy,
                    batch_size,
                    fail_fast,
                    auto_rollback,
                    on_error,
                    action,
                );
            }
            _ => panic!("expected a switch command"),
        }
    }

    #[test]
    fn parses_dry_run_strategy_and_concurrency() {
        let cli = Cli::parse_from(vec![
            "nod",
            "switch",
            "--dry-run",
            "--concurrency",
            "2",
            "--strategy",
            "canary",
            "--batch-size",
            "3",
            "--fail-fast",
            "--auto-rollback",
            "--action",
            "boot",
        ]);
        match cli.command {
            Commands::Switch {
                target_args:
                    TargetArgs {
                        all,
                        target,
                        tag,
                        role,
                    },
                flake,
                dry_run,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                on_error,
                action,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert!(dry_run);
                assert_eq!(concurrency, 2);
                assert_eq!(strategy, "canary");
                assert_eq!(batch_size, 3);
                assert!(fail_fast);
                assert!(auto_rollback);
                assert_eq!(on_error, None);
                assert_eq!(action, "boot");
                assert!(!all);
                let _ = (target, flake, tag, role);
            }
            _ => panic!("expected a switch command"),
        }
    }

    #[test]
    fn parses_on_error_flag() {
        let cli = Cli::parse_from(vec!["nod", "switch", "--on-error", "continue"]);
        match cli.command {
            Commands::Switch {
                target_args:
                    TargetArgs {
                        all,
                        target,
                        tag,
                        role,
                    },
                flake,
                dry_run,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                on_error,
                action,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert_eq!(on_error, Some("continue".to_string()));
                assert!(!all);
                let _ = (
                    target,
                    flake,
                    tag,
                    role,
                    dry_run,
                    concurrency,
                    strategy,
                    batch_size,
                    fail_fast,
                    auto_rollback,
                    action,
                );
            }
            _ => panic!("expected a switch command"),
        }
    }

    #[test]
    fn parses_plan_target_tag_role_and_all() {
        let plan = Cli::try_parse_from(vec![
            "nod", "plan", "atlas", "--tag", "server", "--role", "desktop", "--all",
        ])
        .expect("valid plan invocation should parse");
        match plan.command {
            Commands::Plan {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("desktop".to_string()));
                assert!(all);
                let _ = flake;
            }
            _ => panic!("expected a plan command"),
        }
    }

    #[test]
    fn parses_diff_target_tag_role_and_all() {
        let diff = Cli::try_parse_from(vec![
            "nod", "diff", "web-*", "--tag", "prod", "--role", "server", "--all",
        ])
        .expect("valid diff invocation should parse");
        match diff.command {
            Commands::Diff {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
            } => {
                assert_eq!(target, Some("web-*".to_string()));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("server".to_string()));
                assert!(all);
                let _ = flake;
            }
            _ => panic!("expected a diff command"),
        }
    }

    #[test]
    fn parses_status_target_tag_role_and_all() {
        let status = Cli::try_parse_from(vec![
            "nod", "status", "atlas", "--tag", "server", "--role", "desktop", "--all",
        ])
        .expect("valid status invocation should parse");
        match status.command {
            Commands::Status {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("desktop".to_string()));
                assert!(all);
                let _ = flake;
            }
            _ => panic!("expected a status command"),
        }

        let bare = Cli::try_parse_from(vec!["nod", "status"]).expect("bare status should parse");
        match bare.command {
            Commands::Status {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
            } => {
                assert_eq!(target, None);
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!all);
                let _ = flake;
            }
            _ => panic!("expected a status command"),
        }
    }

    #[test]
    fn parses_rollback_target_tag_role_and_all() {
        let roll = Cli::try_parse_from(vec![
            "nod", "rollback", "atlas", "--tag", "server", "--role", "db", "--all",
        ])
        .expect("valid rollback invocation should parse");
        match roll.command {
            Commands::Rollback {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                approval_id: _,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("db".to_string()));
                assert!(all);
                let _ = flake;
            }
            _ => panic!("expected a rollback command"),
        }
    }

    #[test]
    fn parses_audit_limit_and_json() {
        let audit = Cli::try_parse_from(vec!["nod", "audit", "atlas", "--limit", "5", "--json"])
            .expect("valid audit invocation should parse");
        assert!(audit.json);
        match audit.command {
            Commands::Audit {
                flake,
                target,
                limit,
                verify,
                socket,
            } => {
                assert_eq!(flake, ".");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(limit, Some(5));
                assert!(!verify);
                assert!(socket.is_none());
            }
            _ => panic!("expected an audit command"),
        }
    }

    #[test]
    fn parses_audit_with_flake() {
        let audit = Cli::try_parse_from(vec![
            "nod",
            "audit",
            "--flake",
            "/srv/nixos",
            "--limit",
            "3",
        ])
        .expect("valid audit invocation with the flake flag should parse");
        assert!(!audit.json);
        match audit.command {
            Commands::Audit {
                flake,
                target,
                limit,
                verify,
                socket,
            } => {
                assert_eq!(flake, "/srv/nixos");
                assert_eq!(target, None);
                assert_eq!(limit, Some(3));
                assert!(!verify);
                assert!(socket.is_none());
            }
            _ => panic!("expected an audit command"),
        }
    }

    #[test]
    fn parses_drift_target_tag_role_all_and_json() {
        let drift = Cli::try_parse_from(vec![
            "nod", "drift", "atlas", "--tag", "server", "--role", "db", "--all", "--json",
        ])
        .expect("valid drift invocation should parse");
        assert!(drift.json);
        match drift.command {
            Commands::Drift {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
            } => {
                assert_eq!(flake, ".");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("db".to_string()));
                assert!(all);
            }
            _ => panic!("expected a drift command"),
        }
    }

    #[test]
    fn parses_drift_with_flake() {
        let drift = Cli::try_parse_from(vec![
            "nod",
            "drift",
            "atlas",
            "--flake",
            "/etc/nixos",
            "--all",
            "--json",
        ])
        .expect("valid drift invocation with the flake flag should parse");
        assert!(drift.json);
        match drift.command {
            Commands::Drift {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
            } => {
                assert_eq!(flake, "/etc/nixos");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(all);
            }
            _ => panic!("expected a drift command"),
        }
    }

    #[test]
    fn parses_test_target_tag_role_and_all() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "test",
            "atlas",
            "--flake",
            "/tmp/flake",
            "--tag",
            "server",
            "--role",
            "desktop",
            "--all",
            "--concurrency",
            "2",
            "--strategy",
            "canary",
            "--batch-size",
            "3",
            "--fail-fast",
            "--auto-rollback",
        ])
        .expect("valid test invocation should parse");
        match cli.command {
            Commands::Test {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(flake, Some(PathBuf::from("/tmp/flake")));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("desktop".to_string()));
                assert!(all);
                assert_eq!(concurrency, Some(2));
                assert_eq!(strategy, Some("canary".to_string()));
                assert_eq!(batch_size, Some(3));
                assert!(fail_fast);
                assert!(auto_rollback);
            }
            _ => panic!("expected a test command"),
        }
    }

    #[test]
    fn parses_bare_test_with_defaults() {
        let cli = Cli::parse_from(vec!["nod", "test"]);
        match cli.command {
            Commands::Test {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert_eq!(target, None);
                assert_eq!(flake, None);
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!all);
                assert_eq!(concurrency, None);
                assert_eq!(strategy, None);
                assert_eq!(batch_size, None);
                assert!(!fail_fast);
                assert!(!auto_rollback);
            }
            _ => panic!("expected a test command"),
        }
    }

    #[test]
    fn parses_boot_target_tag_role_and_all() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "boot",
            "atlas",
            "--flake",
            "/tmp/flake",
            "--tag",
            "server",
            "--role",
            "desktop",
            "--all",
        ])
        .expect("valid boot invocation should parse");
        match cli.command {
            Commands::Boot {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                concurrency,
                strategy,
                batch_size,
                fail_fast,
                auto_rollback,
                plan_hash: _,
                approval_id: _,
                canary_hold_secs: _,
                require_canary_healthy: _,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(flake, Some(PathBuf::from("/tmp/flake")));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("desktop".to_string()));
                assert!(all);
                assert_eq!(concurrency, None);
                assert_eq!(strategy, None);
                assert_eq!(batch_size, None);
                assert!(!fail_fast);
                assert!(!auto_rollback);
            }
            _ => panic!("expected a boot command"),
        }
    }

    #[test]
    fn parses_build_target_out_link_and_concurrency() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "build",
            "web-*",
            "--tag",
            "prod",
            "--role",
            "server",
            "--all",
            "--out-link",
            "/tmp/result",
            "--concurrency",
            "2",
        ])
        .expect("valid build invocation should parse");
        match cli.command {
            Commands::Build {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                builder,
                out_link,
                concurrency,
                ..
            } => {
                assert_eq!(target, Some("web-*".to_string()));
                assert_eq!(flake, None);
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("server".to_string()));
                assert!(all);
                assert_eq!(builder, None);
                assert_eq!(out_link, Some(PathBuf::from("/tmp/result")));
                assert_eq!(concurrency, Some(2));
            }
            _ => panic!("expected a build command"),
        }
    }

    #[test]
    fn parses_build_with_builder() {
        let cli = Cli::parse_from(vec![
            "nod",
            "build",
            "web-01",
            "--builder",
            "buildy",
            "--out-link",
            "/tmp/result",
        ]);
        match cli.command {
            Commands::Build {
                target_args:
                    TargetArgs {
                        target,
                        tag,
                        role,
                        all,
                    },
                flake,
                builder,
                out_link,
                concurrency,
                ..
            } => {
                assert_eq!(target, Some("web-01".to_string()));
                assert_eq!(builder, Some("buildy".to_string()));
                assert_eq!(out_link, Some(PathBuf::from("/tmp/result")));
                let _ = (flake, tag, role, all, concurrency);
            }
            _ => panic!("expected a build command"),
        }
    }

    #[test]
    fn parses_exec_target_tag_role_all_filters_and_command() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "exec",
            "web-*",
            "--flake",
            "/tmp/flake",
            "--tag",
            "prod",
            "--role",
            "server",
            "--all",
            "--concurrency",
            "2",
            "--fail-fast",
            "--json",
            "--",
            "uptime",
            "-p",
        ])
        .expect("valid exec invocation should parse");
        assert!(cli.json);
        match cli.command {
            Commands::Exec {
                target,
                flake,
                tag,
                role,
                all,
                concurrency,
                fail_fast,
                approval_id: _,
                command,
            } => {
                assert_eq!(target, Some("web-*".to_string()));
                assert_eq!(flake, Some(PathBuf::from("/tmp/flake")));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("server".to_string()));
                assert!(all);
                assert_eq!(concurrency, Some(2));
                assert!(fail_fast);
                assert_eq!(command, ["uptime", "-p"]);
            }
            _ => panic!("expected an exec command"),
        }
    }

    #[test]
    fn parses_bare_exec_with_defaults() {
        let cli = Cli::parse_from(vec!["nod", "exec", "--", "echo", "hi"]);
        assert!(!cli.json);
        match cli.command {
            Commands::Exec {
                target,
                flake,
                tag,
                role,
                all,
                concurrency,
                fail_fast,
                approval_id: _,
                command,
            } => {
                assert_eq!(target, None);
                assert_eq!(flake, None);
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!all);
                assert_eq!(concurrency, None);
                assert!(!fail_fast);
                assert_eq!(command, ["echo", "hi"]);
            }
            _ => panic!("expected an exec command"),
        }
    }

    #[test]
    fn parses_exec_short_flags_and_globbing_target() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "exec",
            "db-*",
            "-t",
            "prod",
            "-r",
            "db",
            "-a",
            "-f",
            "/tmp/flake",
            "-c",
            "3",
            "--",
            "systemctl",
            "status",
            "postgres",
        ])
        .expect("valid exec short flags should parse");
        assert!(!cli.json);
        match cli.command {
            Commands::Exec {
                target,
                flake,
                tag,
                role,
                all,
                concurrency,
                fail_fast,
                approval_id: _,
                command,
            } => {
                assert_eq!(target, Some("db-*".to_string()));
                assert_eq!(flake, Some(PathBuf::from("/tmp/flake")));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("db".to_string()));
                assert!(all);
                assert_eq!(concurrency, Some(3));
                assert!(!fail_fast);
                assert_eq!(command, ["systemctl", "status", "postgres"]);
            }
            _ => panic!("expected an exec command"),
        }
    }

    #[test]
    fn parses_global_machine_output_flags() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "--json",
            "--log-format",
            "json",
            "--color",
            "never",
            "capabilities",
        ])
        .expect("global output flags should parse");
        assert!(cli.json);
        assert!(!cli.json_stream);
        assert_eq!(cli.log_format, LogFormat::Json);
        assert_eq!(cli.color, ColorChoice::Never);
        assert!(matches!(cli.command, Commands::Capabilities));
    }

    #[test]
    fn parses_json_stream_and_offline_sync_status() {
        let cli = Cli::try_parse_from(vec!["nod", "--json-stream", "sync", "status", "--offline"])
            .expect("json-stream and --offline should parse");
        assert!(cli.json_stream);
        match cli.command {
            Commands::Sync {
                command: Some(SyncCommand::Status { offline, drift, .. }),
                ..
            } => {
                assert!(offline);
                assert!(!drift);
            }
            _ => panic!("expected sync status"),
        }
    }

    #[test]
    fn parses_sync_rollback_subcommand_with_scope_and_preview_flags() {
        let cli = Cli::try_parse_from([
            "nod",
            "sync",
            "--flake",
            ".",
            "--state-dir",
            "/tmp/nod-state",
            "rollback",
            "atlas",
            "--dry-run",
            "--plan-hash",
            "sha256:abc",
            "--approval-id",
            "approval-1",
        ])
        .expect("sync rollback flags parse");
        let Commands::Sync {
            sync,
            command:
                Some(SyncCommand::Rollback {
                    target_args,
                    dry_run,
                    plan_hash,
                    approval_id,
                }),
            ..
        } = cli.command
        else {
            panic!("expected sync rollback");
        };
        assert_eq!(
            sync.state_dir.as_deref(),
            Some(std::path::Path::new("/tmp/nod-state"))
        );
        assert_eq!(target_args.target.as_deref(), Some("atlas"));
        assert!(dry_run);
        assert_eq!(plan_hash.as_deref(), Some("sha256:abc"));
        assert_eq!(approval_id.as_deref(), Some("approval-1"));
    }

    #[test]
    fn parses_canary_gate_flags_on_lifecycle_sync_and_daemon_commands() {
        let cli = Cli::try_parse_from(vec![
            "nod",
            "switch",
            "--strategy",
            "canary",
            "--canary-hold-secs",
            "30",
            "--require-canary-healthy",
        ])
        .expect("switch canary flags parse");
        match cli.command {
            Commands::Switch {
                canary_hold_secs,
                require_canary_healthy,
                ..
            } => {
                assert_eq!(canary_hold_secs, 30);
                assert!(require_canary_healthy);
            }
            _ => panic!("expected switch"),
        }

        let cli = Cli::try_parse_from(vec![
            "nod",
            "test",
            "--canary-hold-secs",
            "5",
            "--require-canary-healthy",
        ])
        .expect("test canary flags parse");
        match cli.command {
            Commands::Test {
                canary_hold_secs,
                require_canary_healthy,
                ..
            } => {
                assert_eq!(canary_hold_secs, 5);
                assert!(require_canary_healthy);
            }
            _ => panic!("expected test"),
        }

        let cli = Cli::try_parse_from(vec![
            "nod",
            "boot",
            "--canary-hold-secs",
            "7",
            "--require-canary-healthy",
        ])
        .expect("boot canary flags parse");
        match cli.command {
            Commands::Boot {
                canary_hold_secs,
                require_canary_healthy,
                ..
            } => {
                assert_eq!(canary_hold_secs, 7);
                assert!(require_canary_healthy);
            }
            _ => panic!("expected boot"),
        }

        let cli = Cli::try_parse_from(vec![
            "nod",
            "sync",
            "--canary-hold-secs",
            "12",
            "--require-canary-healthy",
            "--once",
        ])
        .expect("sync canary flags parse");
        match cli.command {
            Commands::Sync { sync, .. } => {
                assert_eq!(sync.canary_hold_secs, Some(12));
                assert_eq!(sync.require_canary_healthy, Some(true));
            }
            _ => panic!("expected sync"),
        }

        let cli = Cli::try_parse_from(vec![
            "nod",
            "daemon",
            "--canary-hold-secs",
            "9",
            "--require-canary-healthy",
        ])
        .expect("daemon canary flags parse");
        match cli.command {
            Commands::Daemon { sync, .. } => {
                assert_eq!(sync.canary_hold_secs, Some(9));
                assert_eq!(sync.require_canary_healthy, Some(true));
            }
            _ => panic!("expected daemon"),
        }
    }
}
