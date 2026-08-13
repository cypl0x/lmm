//! Command-line surface.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// lmm — lend my machine.
///
/// A peer-to-peer build network that extends Nix rather than replacing it.
/// Running `lmm` with no arguments picks up the flake in the current directory
/// and builds it, offloading to whichever peer can do it fastest.
#[derive(Debug, Parser)]
// `about` is intentionally not set to the crate description: the doc comment
// above says something useful, and "lmm command-line interface" does not.
#[command(
    name = "lmm",
    version,
    // A bare `lmm` is the primary interface, so no subcommand is not an error.
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// What to build when no subcommand is given. Defaults to the flake here.
    #[arg(value_name = "INSTALLABLE")]
    pub installable: Option<String>,

    /// Increase logging verbosity. Repeat for more detail.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Suppress all output except errors.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Emit machine-readable JSON instead of formatted text.
    #[arg(long, global = true)]
    pub json: bool,

    /// Override the configuration file.
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Build something, offloading to peers when that is faster.
    Build(BuildArgs),

    /// Offer this machine to the network.
    Serve(ServeArgs),

    /// List peers currently offering to build.
    Peers(PeersArgs),

    /// Show this machine's capabilities and current activity.
    Status,

    /// Show this node's identity, for sharing with peers.
    Id,

    /// Emit a nix.conf builders specification for discovered peers.
    ///
    /// The interop seam: feed this to `nix build --builders` and stock Nix will
    /// use the peers directly, with no lmm involvement in the build itself.
    Builders(BuildersArgs),

    /// Run as a Model Context Protocol server, so agents can drive lmm.
    Mcp,

    /// Open the terminal dashboard.
    Tui,

    /// Inspect or edit configuration.
    Config(ConfigArgs),
}

#[derive(Debug, clap::Args)]
pub struct BuildArgs {
    /// What to build: `.`, `.#package`, `nixpkgs#hello`.
    #[arg(value_name = "INSTALLABLE", default_value = ".")]
    pub installable: String,

    /// Build here instead of offloading.
    #[arg(long)]
    pub local: bool,

    /// Offload only; fail rather than falling back to a local build.
    #[arg(long, conflicts_with = "local")]
    pub remote_only: bool,

    /// Send the job to this specific peer.
    #[arg(long, value_name = "PEER_ID")]
    pub peer: Option<String>,

    /// Skip substituters and build even if a cache has the result.
    #[arg(long)]
    pub no_substitute: bool,

    /// Report the chosen plan without building.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// Maximum concurrent builds. Defaults to a quarter of the cores.
    #[arg(long, value_name = "N")]
    pub max_jobs: Option<usize>,

    /// Cores each build may use.
    #[arg(long, value_name = "N")]
    pub cores: Option<usize>,

    /// Stop accepting jobs when free memory drops below this, e.g. `4G`.
    #[arg(long, value_name = "SIZE")]
    pub min_free_memory: Option<String>,

    /// Stop accepting jobs when free store space drops below this.
    #[arg(long, value_name = "SIZE")]
    pub min_free_disk: Option<String>,

    /// Kill builds exceeding this duration, e.g. `2h`.
    #[arg(long, value_name = "DURATION")]
    pub max_build_time: Option<String>,

    /// Only accept jobs from these peers. Repeatable.
    #[arg(long = "allow", value_name = "PEER_ID")]
    pub allow: Vec<String>,

    /// Refuse jobs from these peers. Repeatable. Overrides --allow.
    #[arg(long = "deny", value_name = "PEER_ID")]
    pub deny: Vec<String>,

    /// Advertise extra Nix system features beyond those detected.
    #[arg(long = "feature", value_name = "FEATURE")]
    pub features: Vec<String>,

    /// Named network to join. Peers only see others in the same one.
    #[arg(long, value_name = "NAME")]
    pub network: Option<String>,

    /// Start paused; accept jobs only after being resumed.
    #[arg(long)]
    pub paused: bool,
}

#[derive(Debug, clap::Args)]
pub struct PeersArgs {
    /// Only show peers able to build for this system.
    #[arg(long, value_name = "SYSTEM")]
    pub system: Option<String>,

    /// Only show peers offering all of these features.
    #[arg(long = "feature", value_name = "FEATURE")]
    pub features: Vec<String>,

    /// Include peers that are paused or full.
    #[arg(long)]
    pub all: bool,

    /// How long to wait for discovery.
    #[arg(long, value_name = "DURATION", default_value = "5s")]
    pub timeout: String,
}

#[derive(Debug, clap::Args)]
pub struct BuildersArgs {
    /// Write to this file instead of stdout.
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// How long to wait for discovery.
    #[arg(long, value_name = "DURATION", default_value = "5s")]
    pub timeout: String,
}

#[derive(Debug, clap::Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    /// Print the effective configuration.
    Show,
    /// Print the path to the configuration file.
    Path,
    /// Write a configuration file with the current defaults.
    Init {
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
}

/// How much detail to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Verbosity {
    Quiet,
    Normal,
    Verbose,
    Debug,
}

impl Cli {
    pub fn verbosity(&self) -> Verbosity {
        if self.quiet {
            return Verbosity::Quiet;
        }
        match self.verbose {
            0 => Verbosity::Normal,
            1 => Verbosity::Verbose,
            _ => Verbosity::Debug,
        }
    }

    /// The tracing filter implied by the verbosity flags.
    pub fn log_filter(&self) -> &'static str {
        match self.verbosity() {
            Verbosity::Quiet => "error",
            // Default to warnings only: a build tool's normal output should be
            // about the build, not about the tool.
            Verbosity::Normal => "warn",
            Verbosity::Verbose => "info,lmm_net=debug,lmm_core=debug",
            Verbosity::Debug => "debug,lmm_net=trace",
        }
    }
}

/// Parse a human-written byte size: `512M`, `4G`, `1.5T`, or plain bytes.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty size".into());
    }

    let (num, suffix) = s.split_at(
        s.find(|c: char| !c.is_ascii_digit() && c != '.' && c != '_')
            .unwrap_or(s.len()),
    );
    let num: f64 = num
        .replace('_', "")
        .parse()
        .map_err(|_| format!("invalid number in size {s:?}"))?;

    if num < 0.0 {
        return Err(format!("size cannot be negative: {s:?}"));
    }

    // Binary multipliers, matching how Nix and most tools report sizes.
    let mult: u64 = match suffix.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1u64 << 40,
        other => return Err(format!("unknown size suffix {other:?}")),
    };

    Ok((num * mult as f64) as u64)
}

/// Parse a human-written duration: `30s`, `5m`, `2h`.
pub fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    humantime::parse_duration(s.trim()).map_err(|e| format!("invalid duration {s:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_definition_is_internally_consistent() {
        // Catches conflicting arg names, bad defaults and duplicate shorts at
        // test time rather than on a user's first run.
        Cli::command().debug_assert();
    }

    #[test]
    fn a_bare_invocation_means_build_here() {
        let cli = Cli::try_parse_from(["lmm"]).unwrap();
        assert!(cli.command.is_none());
        assert!(cli.installable.is_none());
    }

    #[test]
    fn a_bare_installable_needs_no_subcommand() {
        let cli = Cli::try_parse_from(["lmm", ".#hello"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.installable.as_deref(), Some(".#hello"));
    }

    #[test]
    fn subcommands_parse_with_their_flags() {
        let cli = Cli::try_parse_from(["lmm", "serve", "--max-jobs", "4", "--paused"]).unwrap();
        match cli.command {
            Some(Command::Serve(a)) => {
                assert_eq!(a.max_jobs, Some(4));
                assert!(a.paused);
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn repeatable_flags_accumulate() {
        let cli =
            Cli::try_parse_from(["lmm", "serve", "--allow", "aaa", "--allow", "bbb"]).unwrap();
        match cli.command {
            Some(Command::Serve(a)) => assert_eq!(a.allow, vec!["aaa", "bbb"]),
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn mutually_exclusive_flags_are_rejected() {
        // --local and --remote-only are contradictory; better to say so than
        // to silently pick one.
        assert!(Cli::try_parse_from(["lmm", "build", "--local", "--remote-only"]).is_err());
        assert!(Cli::try_parse_from(["lmm", "-v", "-q"]).is_err());
    }

    #[test]
    fn verbosity_flags_map_to_log_filters() {
        let f = |args: &[&str]| Cli::try_parse_from(args).unwrap().log_filter();

        // Normal runs should be about the build, not about lmm.
        assert_eq!(f(&["lmm"]), "warn");
        assert_eq!(f(&["lmm", "-q"]), "error");
        assert!(f(&["lmm", "-v"]).starts_with("info"));
        assert!(f(&["lmm", "-vv"]).starts_with("debug"));
    }

    #[test]
    fn global_flags_work_after_a_subcommand() {
        let cli = Cli::try_parse_from(["lmm", "peers", "--json", "-v"]).unwrap();
        assert!(cli.json);
        assert_eq!(cli.verbose, 1);
    }

    #[test]
    fn parses_human_written_sizes() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("1K").unwrap(), 1 << 10);
        assert_eq!(parse_size("4G").unwrap(), 4u64 << 30);
        assert_eq!(parse_size("2TiB").unwrap(), 2u64 << 40);
        assert_eq!(
            parse_size("1.5G").unwrap(),
            (1.5 * (1u64 << 30) as f64) as u64
        );
        // Case and whitespace should not matter to someone typing quickly.
        assert_eq!(parse_size(" 8g ").unwrap(), 8u64 << 30);
        assert_eq!(parse_size("16_384").unwrap(), 16384);
    }

    #[test]
    fn rejects_nonsense_sizes() {
        for bad in ["", "abc", "12X", "-5G", "G"] {
            assert!(parse_size(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn parses_human_written_durations() {
        assert_eq!(parse_duration("30s").unwrap().as_secs(), 30);
        assert_eq!(parse_duration("5m").unwrap().as_secs(), 300);
        assert_eq!(parse_duration("2h").unwrap().as_secs(), 7200);
        assert!(parse_duration("soon").is_err());
    }

    #[test]
    fn config_subcommands_parse() {
        let cli = Cli::try_parse_from(["lmm", "config", "init", "--force"]).unwrap();
        match cli.command {
            Some(Command::Config(a)) => {
                assert!(matches!(a.action, ConfigAction::Init { force: true }));
            }
            other => panic!("expected Config, got {other:?}"),
        }
    }
}
