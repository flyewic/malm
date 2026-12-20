//! Command-line interface definitions for `malm`.

use std::ffi::OsString;

use clap::{Args, Parser, Subcommand};
use malm_core::shell::Shell;
use miette::{Result, bail};

/// Top-level CLI arguments for `malm`.
#[derive(Debug, Parser)]
#[command(
    name = "malm",
    version,
    about = "Fast, Nix-backed dev environment manager with pluggable backends"
)]
pub(crate) struct Cli {
    /// Emit machine-readable JSON on stdout.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    /// Print the built-in agent skill manual (Markdown) and exit.
    #[arg(long, conflicts_with = "json")]
    pub(crate) skill: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

impl Cli {
    /// Validates cross-flag constraints not expressible in clap attributes alone.
    pub(crate) fn validate(&self) -> Result<()> {
        if self.skill && self.command.is_some() {
            bail!("`--skill` cannot be combined with a subcommand");
        }
        Ok(())
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
    /// Create a starter `malm.toml` in the current directory.
    Init,
    /// Add or update tools (or `--lib` libraries) in `malm.toml`, lock, and install.
    Use {
        /// Package specs in `[backend:]name[@version]` format.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Add packages under `[libraries]` instead of `[tools]`.
        #[arg(long)]
        lib: bool,
        /// Explicit backend override (e.g. `nix`).
        #[arg(long)]
        backend: Option<String>,
        /// Edit the global `~/.config/malm/config.toml` instead of local `malm.toml`.
        #[arg(long, short)]
        global: bool,
    },
    /// Remove tools or libraries from `malm.toml`, update `malm.lock`, and refresh cache.
    Remove {
        /// Package names to remove.
        #[arg(required = true)]
        names: Vec<String>,
        /// Only remove from `[tools]`.
        #[arg(long, conflicts_with = "lib")]
        tool: bool,
        /// Only remove from `[libraries]`.
        #[arg(long, conflicts_with = "tool")]
        lib: bool,
        /// Edit the global `~/.config/malm/config.toml` instead of local `malm.toml`.
        #[arg(long, short)]
        global: bool,
    },
    /// Resolve unlocked packages, realize all backends, and populate the env cache.
    Install,
    /// Re-resolve version prefixes against backend indexes and rebuild.
    Update {
        /// Optional package names to update (updates all when omitted).
        packages: Vec<String>,
    },
    /// Launch an ephemeral subshell with the requested packages.
    Shell {
        /// Package specs in `[backend:]name[@version]` format.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Treat specs as `[libraries]` instead of `[tools]`.
        #[arg(long)]
        lib: bool,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
    },
    /// Run a one-off command inside an ephemeral environment.
    X {
        /// Package specs followed by `-- <command> [args...]`.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Treat specs as `[libraries]` instead of `[tools]`.
        #[arg(long)]
        lib: bool,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
        /// Command and arguments to execute after `--`.
        #[arg(last = true, required = true)]
        cmd: Vec<OsString>,
    },
    /// Search a backend's package index.
    Search {
        /// Search query.
        query: String,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
    },
    /// List available versions for a package.
    Versions {
        /// Package name.
        package: String,
        /// Explicit backend override.
        #[arg(long)]
        backend: Option<String>,
    },
    /// Print the shell hook script to eval in your shell rc file.
    Activate {
        /// Target shell (`bash`, `zsh`, or `fish`).
        shell: Shell,
    },
    /// Generate shell tab-completion scripts (`bash`, `zsh`, or `fish`).
    Completions {
        /// Target shell (`bash`, `zsh`, or `fish`).
        shell: Shell,
    },
    /// Internal hot-path hook called by `malm activate` on `cd` / prompt.
    HookEnv {
        /// Target shell (`bash`, `zsh`, or `fish`).
        #[arg(long)]
        shell: Shell,
    },
    /// Inspect discovered configs, cache status, and active environment.
    Doctor,
    /// Clean cached environments, GC roots, and index files with granular filters.
    Clean(CleanArgs),
    /// Manage the local environment cache and GC roots.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(Debug, Args)]
#[expect(clippy::struct_excessive_bools, reason = "CLI flags for `malm clean`")]
pub(crate) struct CleanArgs {
    /// Preview what would be cleaned without deleting anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Clean all non-ignored cached envs, GC roots, and index files.
    #[arg(long)]
    pub(crate) all: bool,
    /// Clean envs whose project was deleted or whose config/lockfile changed.
    #[arg(long)]
    pub(crate) stale: bool,
    /// Clean cached `malm shell` / `malm x` ephemeral environments.
    #[arg(long)]
    pub(crate) ephemeral: bool,
    /// Clean envs unused for longer than this duration (e.g. `7d`, `24h`, `30m`).
    #[arg(long)]
    pub(crate) older_than: Option<String>,
    /// Clean cached Nixhub index JSON files.
    #[arg(long)]
    pub(crate) index: bool,
    /// Restrict cleanup to specific repo path(s) or prefixes (repeatable).
    #[arg(long = "repo")]
    pub(crate) repos: Vec<String>,
    /// Protect specific repo path(s) or prefixes from cleanup (repeatable).
    #[arg(long = "ignore")]
    pub(crate) ignore: Vec<String>,
    /// Run `nix-collect-garbage` after unpinning GC roots.
    #[arg(long)]
    pub(crate) nix_gc: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CacheAction {
    /// Remove broken or superseded env cache entries and orphaned GC roots.
    Gc,
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::Cli;

    #[test]
    fn parses_skill_and_json_flags() {
        let skill = Cli::try_parse_from(["malm", "--skill"]).unwrap();
        assert!(skill.skill);
        assert!(skill.command.is_none());
        assert!(skill.validate().is_ok());

        assert!(Cli::try_parse_from(["malm", "--skill", "--json"]).is_err());

        let skill_with_sub = Cli::try_parse_from(["malm", "--skill", "doctor"]).unwrap();
        assert!(skill_with_sub.validate().is_err());

        let doctor_json = Cli::try_parse_from(["malm", "--json", "doctor"]).unwrap();
        assert!(doctor_json.json);
        assert!(doctor_json.command.is_some());
    }
}
