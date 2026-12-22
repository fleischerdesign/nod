use clap::{Parser, Subcommand, ValueEnum};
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
/// here; `ssh`/`exec` keep their own short forms (`-t`/`-r`/`-a`) and inline
/// declarations to preserve their exact CLI surface.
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
#[derive(clap::Args, Debug, Default)]
pub struct SyncArgs {
    /// Upstream Git remote name
    #[arg(long, default_value = "origin")]
    pub remote: String,

    /// Target Git branch
    #[arg(long, default_value = "main")]
    pub branch: String,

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
    #[arg(long, default_value_t = 60)]
    pub interval: u64,

    /// Remote-head check interval in seconds; 0 disables the gate
    #[arg(long, default_value_t = 15)]
    pub gate_interval: u64,

    /// First retry delay in seconds for a host that does not answer
    #[arg(long, default_value_t = 60)]
    pub offline_backoff: u64,

    /// Ceiling in seconds for the offline retry delay
    #[arg(long, default_value_t = 1800)]
    pub offline_backoff_max: u64,

    /// Seconds offline after which a host is reported as gone; 0 disables it
    #[arg(long, default_value_t = 86400)]
    pub gone_after: u64,

    /// Random spread applied to the interval, in percent (0-50)
    #[arg(long, default_value_t = 10)]
    pub jitter: u8,

    /// Directory holding the reconciler state document and lock.
    /// `NOD_STATE_DIR` is the environment fallback when the flag is omitted.
    #[arg(long, default_value = "/var/lib/nod", env = "NOD_STATE_DIR")]
    pub state_dir: PathBuf,

    /// Rollout strategy: all, canary or batch
    #[arg(long, default_value = "batch")]
    pub strategy: String,

    /// Wave size for the batch strategy
    #[arg(long, default_value_t = 1)]
    pub batch_size: usize,

    /// Maximum in-flight hosts
    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,

    /// Abort the rollout on the first failed host
    #[arg(long)]
    pub fail_fast: bool,

    /// Leave an unhealthy host on its failed generation instead of rolling back
    #[arg(long)]
    pub no_auto_rollback: bool,

    /// Seconds to hold the canary before promoting remaining waves
    #[arg(long, value_name = "SECS", default_value_t = 0)]
    pub canary_hold_secs: u64,

    /// Require the canary host to be healthy before promoting remaining waves
    #[arg(long)]
    pub require_canary_healthy: bool,

    /// Allow integrating a revision that is not a descendant of the applied one
    #[arg(long)]
    pub allow_downgrade: bool,

    /// Require a verified signature on the integrated revision
    #[arg(long)]
    pub require_signature: bool,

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

/// Common SSH connection overrides shared by the deploy/preview/diff
/// commands (DRY — previously re-declared per command). Rollback deliberately
/// keeps its own `--user`/`--port` (it has no `--identity-file`), so only
/// commands that genuinely accept all three flatten this in.
#[derive(clap::Args, Debug, Default)]
pub struct SshArgs {
    /// Override the SSH user for every targeted host
    #[arg(long, value_name = "USER")]
    pub user: Option<String>,

    /// Override the SSH port for every targeted host
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Override the SSH identity file for every targeted host
    #[arg(long, value_name = "PATH")]
    pub identity_file: Option<PathBuf>,
}

impl From<SshArgs> for crate::domain::config::CliOverrides {
    fn from(args: SshArgs) -> Self {
        Self {
            user: args.user,
            port: args.port,
            identity_file: args.identity_file,
        }
    }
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

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Rebuild and activate NixOS configurations (local or remote)
    Switch {
        #[command(flatten)]
        target_args: TargetArgs,

        #[command(flatten)]
        ssh_args: SshArgs,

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

        #[command(flatten)]
        ssh_args: SshArgs,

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

        #[command(flatten)]
        ssh_args: SshArgs,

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

    /// Generate package & systemd unit diff preview before switching
    ///
    /// See also: `plan` for the deployment actions, `drift` for live versus flake.
    Diff {
        #[command(flatten)]
        target_args: TargetArgs,

        #[command(flatten)]
        ssh_args: SshArgs,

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

        #[command(flatten)]
        ssh_args: SshArgs,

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

        /// Override the SSH user for the target
        #[arg(long, value_name = "USER")]
        user: Option<String>,

        /// Override the SSH port for the target
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,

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

    /// Open an interactive SSH session or execute a remote command on a host
    ///
    /// For one command across many hosts, use `exec`.
    Ssh {
        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Target host name or selector
        target: Option<String>,

        /// Filter by tag
        #[arg(short, long)]
        tag: Option<String>,

        /// Filter by role
        #[arg(short, long)]
        role: Option<String>,

        /// Run remote command with sudo or open root shell
        #[arg(long)]
        sudo: bool,

        /// Trailing command and arguments to execute remotely
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Execute an arbitrary shell command across resolved target hosts
    ///
    /// For a single host, use `ssh`.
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

        /// Run command with sudo on remote host
        #[arg(long)]
        sudo: bool,

        /// Maximum concurrent remote executions
        #[arg(short, long)]
        concurrency: Option<usize>,

        /// Abort remaining executions on first failure
        #[arg(long)]
        fail_fast: bool,

        /// Shell command and trailing arguments to execute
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

        /// Destination store URI (e.g. 'ssh://user@host')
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

    /// Launch interactive Nix REPL with host configuration pre-loaded
    Repl {
        /// Target host name (defaults to local host if omitted)
        target: Option<String>,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,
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

    /// Reconcile declared state against a provider API (ADR-030)
    Reconcile {
        /// Provider name declared in the fleet (flake `nod` output or `.nod.toml`)
        provider: Option<String>,

        /// Provider executable (overrides the configured command)
        #[arg(long)]
        command: Option<PathBuf>,

        /// JSON file with the provider settings (overrides the configured ones)
        #[arg(long)]
        settings: Option<PathBuf>,

        /// Desired state: an array or an object with a `resources` array
        #[arg(long)]
        desired: Option<PathBuf>,

        /// Apply the approved changes
        #[arg(long)]
        apply: bool,

        /// Undo the last recorded plan instead of reconciling
        #[arg(long)]
        rollback: bool,

        /// Plan hash returned by a provider plan; verified before writing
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

    /// Bootstrap a bare-metal machine from live ISO using nixos-anywhere and disko
    Bootstrap {
        /// Target host defined in flake
        target: String,

        /// IP address or hostname of machine in live installer environment
        #[arg(long)]
        ip: String,

        /// SSH username for live target (default: root)
        #[arg(long, default_value = "root")]
        user: String,

        /// SSH port on live target
        #[arg(long, default_value = "22")]
        port: u16,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Bypass disko partitioning phase
        #[arg(long)]
        no_disko: bool,

        /// Skip kexec and assume machine is already in an installer kernel
        #[arg(long)]
        no_kexec: bool,

        /// Enable verbose debug output from nixos-anywhere
        #[arg(long)]
        debug: bool,
    },

    /// Scaffold a new Nix flake repository with nod configuration templates
    Init {
        /// Destination directory (default: current directory)
        dir: Option<String>,

        /// Template style: 'minimal', 'fleet', or 'server'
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

        /// Output format (e.g. iso, raw-efi, qcow2)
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

        #[command(subcommand)]
        command: Option<SyncCommand>,
    },

    /// Run as a background systemd GitOps reconciler daemon or control one
    Daemon {
        #[command(subcommand)]
        command: Option<DaemonCommands>,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        #[command(flatten)]
        sync: SyncArgs,

        /// Also reconcile the providers declared in `[providers.<name>]`
        #[arg(long)]
        reconcile_providers: bool,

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
    /// Relay stdin/stdout to a local daemon socket byte-for-byte (SSH bridge)
    #[command(hide = true)]
    Bridge {
        /// Path to the local daemon control socket
        #[arg(long, default_value = DEFAULT_DAEMON_SOCKET)]
        socket: String,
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
            DaemonCommands::Bridge { .. } => None,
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

        /// Compare every selected host's closure (builds them)
        #[arg(long)]
        drift: bool,

        /// Skip the remote-head check (remote_revision and behind become null)
        #[arg(long)]
        offline: bool,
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
    /// Pull and verify a content-addressed store artifact over Iroh blobs
    Pull {
        /// Source Iroh endpoint ticket or HTTP cache base URL
        #[arg(long)]
        source: String,

        /// Explicit source transport (`iroh` or `http`); inferred when omitted
        #[arg(long)]
        transport: Option<String>,

        /// File containing a signed artifact manifest JSON document
        #[arg(long, value_name = "PATH")]
        manifest_file: Option<PathBuf>,

        /// Hash of the canonical signed manifest blob to fetch from the source
        #[arg(long)]
        manifest_hash: Option<String>,

        /// Idempotency key for safe retries
        #[arg(long)]
        idempotency_key: Option<String>,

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
    /// Export explicit Nix store closures and expose them for serving
    Serve {
        /// Explicit Nix store path to export (repeatable)
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,

        /// Artifact id override (single path only)
        #[arg(long)]
        artifact_id: Option<String>,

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
pub enum CacheCommands {
    /// Push built system closures to a remote binary cache
    Push {
        #[command(flatten)]
        target_args: TargetArgs,

        /// Custom path to flake root directory
        #[arg(long, default_value = ".")]
        flake: String,

        /// Destination binary cache URI (e.g. s3://cache, ssh://cache, https://cache.example.com)
        #[arg(long)]
        cache: Option<String>,

        /// Maximum concurrent uploads
        #[arg(long, default_value = "4")]
        concurrency: usize,

        /// Preview cache push operations without uploading
        #[arg(long)]
        dry_run: bool,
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
    /// List providers by their manifests without executing them
    List {
        /// Directory whose subdirectories contain a provider.json
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Print the provider's handshake
    Inspect {
        /// Path to the provider executable
        command: PathBuf,
    },
    /// Print the provider's settings schema
    Schema {
        /// Path to the provider executable
        command: PathBuf,
    },
    /// Run the protocol conformance checks
    Test {
        /// Path to the provider executable
        command: PathBuf,
        /// JSON file with the provider settings
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Also run the write conformance in the provider's declared sandbox
        #[arg(long)]
        write: bool,
        /// Environment variable the provider inherits (repeatable)
        #[arg(long)]
        env: Vec<String>,
    },
    /// Take ownership of resources that already match the declaration
    Adopt {
        /// Provider name declared in the fleet (flake `nod` output or `.nod.toml`)
        provider: Option<String>,
        /// Provider executable (overrides the configured command)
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
    /// Show a read-only summary of every declared provider
    Status {
        /// Provider name (default: every declared provider)
        provider: Option<String>,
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                assert_eq!(user, None);
                assert_eq!(port, None);
                assert_eq!(identity_file, None);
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                    user,
                    port,
                    identity_file,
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                let _ = (target, flake, tag, role, user, port, identity_file);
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                    user,
                    port,
                    identity_file,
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
                    },
                flake,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("desktop".to_string()));
                assert!(all);
                let _ = (flake, user, port, identity_file);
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
                    },
                flake,
            } => {
                assert_eq!(target, Some("web-*".to_string()));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("server".to_string()));
                assert!(all);
                let _ = (flake, user, port, identity_file);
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
                user,
                port,
                approval_id: _,
            } => {
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("server".to_string()));
                assert_eq!(role, Some("db".to_string()));
                assert!(all);
                let _ = (flake, user, port);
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
    fn parses_ssh_bare_with_defaults() {
        let ssh = Cli::parse_from(vec!["nod", "ssh"]);
        match ssh.command {
            Commands::Ssh {
                flake,
                target,
                tag,
                role,
                sudo,
                command,
            } => {
                assert_eq!(flake, ".");
                assert_eq!(target, None);
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!sudo);
                assert!(command.is_empty());
            }
            _ => panic!("expected an ssh command"),
        }
    }

    #[test]
    fn parses_ssh_target_sudo_and_filters() {
        let ssh = Cli::try_parse_from(vec![
            "nod", "ssh", "atlas", "--sudo", "--tag", "prod", "--role", "api",
        ])
        .expect("valid ssh invocation should parse");
        match ssh.command {
            Commands::Ssh {
                flake,
                target,
                tag,
                role,
                sudo,
                command,
            } => {
                assert_eq!(flake, ".");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("api".to_string()));
                assert!(sudo);
                assert!(command.is_empty());
            }
            _ => panic!("expected an ssh command"),
        }
    }

    #[test]
    fn parses_ssh_trailing_command_after_separator() {
        let ssh = Cli::try_parse_from(vec![
            "nod", "ssh", "atlas", "--", "uname", "-a", "-o", "flag",
        ])
        .expect("valid ssh command should parse");
        match ssh.command {
            Commands::Ssh {
                flake,
                target,
                tag,
                role,
                sudo,
                command,
            } => {
                assert_eq!(flake, ".");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(command, ["uname", "-a", "-o", "flag"]);
                assert!(!sudo);
                let _ = (tag, role);
            }
            _ => panic!("expected an ssh command"),
        }
    }

    #[test]
    fn parses_ssh_short_tag_and_role_flags() {
        let ssh = Cli::try_parse_from(vec![
            "nod", "ssh", "atlas", "-t", "prod", "-r", "db", "--sudo", "--", "uname", "-a",
        ])
        .expect("valid ssh short flags should parse");
        match ssh.command {
            Commands::Ssh {
                flake,
                target,
                tag,
                role,
                sudo,
                command,
            } => {
                assert_eq!(flake, ".");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("db".to_string()));
                assert!(sudo);
                assert_eq!(command, ["uname", "-a"]);
            }
            _ => panic!("expected an ssh command"),
        }
    }

    #[test]
    fn parses_ssh_with_flake() {
        let ssh = Cli::try_parse_from(vec!["nod", "ssh", "--flake", "/srv/nixos", "atlas"])
            .expect("valid ssh invocation with the flake flag should parse");
        match ssh.command {
            Commands::Ssh {
                flake,
                target,
                tag,
                role,
                sudo,
                command,
            } => {
                assert_eq!(flake, "/srv/nixos");
                assert_eq!(target, Some("atlas".to_string()));
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!sudo);
                assert!(command.is_empty());
            }
            _ => panic!("expected an ssh command"),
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
            "--user",
            "root",
            "--port",
            "2222",
            "--identity-file",
            "/tmp/key",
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                assert_eq!(user, Some("root".to_string()));
                assert_eq!(port, Some(2222));
                assert_eq!(identity_file, Some(PathBuf::from("/tmp/key")));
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                assert_eq!(user, None);
                assert_eq!(port, None);
                assert_eq!(identity_file, None);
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
                ssh_args:
                    SshArgs {
                        user,
                        port,
                        identity_file,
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
                assert_eq!(user, None);
                assert_eq!(port, None);
                assert_eq!(identity_file, None);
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
            "--sudo",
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
                sudo,
                concurrency,
                fail_fast,
                command,
            } => {
                assert_eq!(target, Some("web-*".to_string()));
                assert_eq!(flake, Some(PathBuf::from("/tmp/flake")));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("server".to_string()));
                assert!(all);
                assert!(sudo);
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
                sudo,
                concurrency,
                fail_fast,
                command,
            } => {
                assert_eq!(target, None);
                assert_eq!(flake, None);
                assert_eq!(tag, None);
                assert_eq!(role, None);
                assert!(!all);
                assert!(!sudo);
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
                sudo,
                concurrency,
                fail_fast,
                command,
            } => {
                assert_eq!(target, Some("db-*".to_string()));
                assert_eq!(flake, Some(PathBuf::from("/tmp/flake")));
                assert_eq!(tag, Some("prod".to_string()));
                assert_eq!(role, Some("db".to_string()));
                assert!(all);
                assert!(!sudo);
                assert_eq!(concurrency, Some(3));
                assert!(!fail_fast);
                assert_eq!(command, ["systemctl", "status", "postgres"]);
            }
            _ => panic!("expected an exec command"),
        }
    }

    #[test]
    fn ssh_args_converts_into_cli_overrides() {
        use crate::domain::config::CliOverrides;
        let args = SshArgs {
            user: Some("philipp".to_string()),
            port: Some(2222),
            identity_file: Some(PathBuf::from("/home/philipp/.ssh/id_ed25519")),
        };
        let overrides: CliOverrides = args.into();
        assert_eq!(overrides.user, Some("philipp".to_string()));
        assert_eq!(overrides.port, Some(2222));
        assert_eq!(
            overrides.identity_file,
            Some(PathBuf::from("/home/philipp/.ssh/id_ed25519"))
        );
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
                assert_eq!(sync.canary_hold_secs, 12);
                assert!(sync.require_canary_healthy);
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
                assert_eq!(sync.canary_hold_secs, 9);
                assert!(sync.require_canary_healthy);
            }
            _ => panic!("expected daemon"),
        }
    }
}
