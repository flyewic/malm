//! CLI data types produced by argument parsing.

use std::ffi::OsString;

use malm_core::shell::Shell;

/// Parsed CLI outcome: either print help/version and exit 0, or run a command.
#[derive(Debug)]
pub(crate) enum ParseOutcome {
    Print(String),
    Run(Cli),
}

/// Top-level CLI arguments for `malm`.
#[derive(Debug)]
pub(crate) struct Cli {
    /// Emit machine-readable JSON on stdout.
    pub(crate) json: bool,
    /// Print the built-in agent skill manual (Markdown) and exit.
    pub(crate) skill: bool,
    pub(crate) command: Option<Commands>,
}

#[derive(Debug)]
pub(crate) enum Commands {
    Init {
        luau: bool,
        flake: Option<String>,
    },
    Use {
        specs: Vec<String>,
        lib: bool,
        backend: Option<String>,
        global: bool,
    },
    Remove {
        names: Vec<String>,
        tool: bool,
        lib: bool,
        global: bool,
    },
    Install,
    Update {
        packages: Vec<String>,
    },
    List,
    Run(RunArgs),
    Tasks {
        all: bool,
    },
    Check,
    Validate {
        backend: Option<String>,
    },
    Types {
        setup: bool,
    },
    Explain {
        topic: Option<String>,
    },
    Shell(EphemeralArgs),
    X {
        env: EphemeralArgs,
        cmd: Vec<OsString>,
    },
    Search {
        query: String,
        backend: Option<String>,
    },
    Versions {
        package: String,
        backend: Option<String>,
    },
    Activate {
        shell: Shell,
    },
    Completions {
        shell: Shell,
    },
    Complete(CompleteKind),
    HookEnv {
        shell: Shell,
    },
    Doctor,
    Clean(CleanArgs),
    Cache {
        action: CacheAction,
    },
}

#[derive(Debug, Default)]
pub(crate) struct EphemeralArgs {
    pub(crate) specs: Vec<String>,
    pub(crate) lib: bool,
    pub(crate) backend: Option<String>,
    pub(crate) flake: Option<String>,
    pub(crate) shell_hook: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RunArgs {
    pub(crate) task: Option<String>,
    pub(crate) args: Vec<String>,
    pub(crate) dry_run: bool,
    pub(crate) yes: bool,
    pub(crate) no_deps: bool,
    pub(crate) passthrough: Vec<OsString>,
}

#[derive(Debug, Default)]
#[expect(clippy::struct_excessive_bools, reason = "CLI flags for `malm clean`")]
pub(crate) struct CleanArgs {
    pub(crate) dry_run: bool,
    pub(crate) all: bool,
    pub(crate) stale: bool,
    pub(crate) ephemeral: bool,
    pub(crate) older_than: Option<String>,
    pub(crate) index: bool,
    pub(crate) repos: Vec<String>,
    pub(crate) ignore: Vec<String>,
    pub(crate) nix_gc: bool,
}

#[derive(Debug)]
pub(crate) enum CacheAction {
    Gc,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CompleteKind {
    Tasks,
    TaskArgs {
        task: String,
        cur: String,
        prior: Vec<String>,
    },
    Packages {
        tool: bool,
        lib: bool,
    },
}
