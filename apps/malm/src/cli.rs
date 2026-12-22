//! Lean, zero-dependency command-line parser and shell completion scripts for `malm`.

use std::ffi::OsString;

use malm_core::shell::Shell;

use crate::output::{AppError, Result};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const MAIN_HELP: &str = "\
Usage: malm [OPTIONS] [COMMAND]

Commands:
  init         Create a starter `malm.toml` (or `--luau` for `malm.luau`)
  use          Add or update tools (or `--lib` libraries) in `malm.toml`, lock, and install
  remove       Remove tools or libraries from `malm.toml`, update `malm.lock`, and refresh cache
  install      Resolve unlocked packages, realize all backends, and populate the env cache
  update       Re-resolve version prefixes against backend indexes and rebuild
  list         List tools and libraries declared in the active environment
  run          Run a declared task (and its dependencies) inside the project environment
  tasks        List tasks declared in `malm.toml` or `malm.luau`
  check        Validate `malm.toml`, typecheck `malm.luau`, and check the task DAG
  validate     Validate config, backend compatibility, host readiness, and lockfile checksums
  types        Print `@malm` Luau types (or `--setup` to configure `.luaurc` for editors)
  explain      Show reference docs for `malm.luau`, `malm.toml`, `task`, `ctx`, and more
  shell        Launch an ephemeral subshell with the requested packages
  x            Run a one-off command inside an ephemeral environment
  search       Search a backend's package index
  versions     List available versions for a package
  activate     Print the shell hook script to eval in your shell rc file
  completions  Generate shell tab-completion scripts (`bash`, `zsh`, or `fish`)
  hook-env     Internal hot-path hook called by `malm activate` on `cd` / prompt
  doctor       Inspect discovered configs, cache status, and active environment
  clean        Clean cached environments, GC roots, and index files with granular filters
  cache        Manage the local environment cache and GC roots
  help         Print this message or the help of the given subcommand

Options:
      --json   Emit machine-readable JSON on stdout
      --skill  Print the built-in agent skill manual (Markdown) and exit
  -h, --help   Print help
  -V, --version Print version
";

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
    Shell {
        specs: Vec<String>,
        lib: bool,
        backend: Option<String>,
    },
    X {
        specs: Vec<String>,
        lib: bool,
        backend: Option<String>,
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

/// Cursor over raw CLI arguments (after `argv[0]`).
struct ArgIter<I> {
    args: I,
    json: bool,
}

impl<I: Iterator<Item = OsString>> ArgIter<I> {
    fn new(mut args: I) -> Self {
        // Skip program name (`argv[0]`).
        drop(args.next());
        Self { args, json: false }
    }

    fn next_os(&mut self) -> Option<OsString> {
        self.args.next()
    }

    fn next_str(&mut self) -> Result<Option<String>> {
        let Some(raw) = self.args.next() else {
            return Ok(None);
        };
        raw.into_string()
            .map(Some)
            .map_err(|bad| AppError::msg(format!("invalid UTF-8 argument: `{}`", bad.display())))
    }

    fn next_value(&mut self, flag: &str) -> Result<String> {
        self.next_str()?
            .ok_or_else(|| AppError::msg(format!("missing value for `{flag}`")))
    }

    fn rest_os(&mut self) -> Vec<OsString> {
        self.args.by_ref().collect()
    }
}

/// Parses CLI arguments from an iterator starting with `argv[0]`.
pub(crate) fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<ParseOutcome> {
    let mut it = ArgIter::new(args.into_iter());
    let mut skill = false;
    let mut subcmd: Option<String> = None;

    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Print(MAIN_HELP.to_owned())),
            "-V" | "--version" => return Ok(ParseOutcome::Print(format!("malm {VERSION}\n"))),
            "--json" => it.json = true,
            "--skill" => skill = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` (run `malm --help`)"
                )));
            }
            _ => {
                subcmd = Some(arg);
                break;
            }
        }
    }

    if skill && it.json {
        return Err(AppError::msg("`--skill` cannot be combined with `--json`"));
    }
    if skill && subcmd.is_some() {
        return Err(AppError::msg(
            "`--skill` cannot be combined with a subcommand",
        ));
    }
    if skill {
        return Ok(ParseOutcome::Run(Cli {
            json: false,
            skill: true,
            command: None,
        }));
    }

    let Some(name) = subcmd else {
        return Ok(ParseOutcome::Run(Cli {
            json: it.json,
            skill: false,
            command: None,
        }));
    };

    let command = match parse_subcommand(&name, &mut it)? {
        SubOutcome::Help(text) => return Ok(ParseOutcome::Print(text)),
        SubOutcome::Cmd(cmd) => cmd,
    };

    Ok(ParseOutcome::Run(Cli {
        json: it.json,
        skill: false,
        command: Some(command),
    }))
}

enum SubOutcome {
    Help(String),
    Cmd(Commands),
}

fn parse_subcommand<I: Iterator<Item = OsString>>(
    name: &str,
    it: &mut ArgIter<I>,
) -> Result<SubOutcome> {
    match name {
        "init" => parse_init(it),
        "install" => parse_no_args(
            it,
            "Usage: malm install\n\nResolve unlocked packages, realize all backends, and populate the env cache.\n",
            Commands::Install,
        ),
        "list" | "ls" => parse_no_args(
            it,
            "Usage: malm list [--json]\n\nList tools and libraries declared in the active environment.\n",
            Commands::List,
        ),
        "help" => parse_help(it),
        "run" => parse_run(it),
        "tasks" => parse_tasks(it),
        "check" => parse_no_args(
            it,
            "Usage: malm check [--json]\n\nValidate `malm.toml`, typecheck `malm.luau`, and verify the task DAG.\n",
            Commands::Check,
        ),
        "validate" => parse_validate(it),
        "types" => parse_types(it),
        "explain" => parse_explain(it),
        "doctor" => parse_no_args(
            it,
            "Usage: malm doctor [--json]\n\nInspect discovered configs, cache status, and active environment.\n",
            Commands::Doctor,
        ),
        "use" => parse_use(it),
        "remove" => parse_remove(it),
        "update" => parse_update(it),
        "shell" => parse_shell(it),
        "x" => parse_x(it),
        "search" => parse_search(it),
        "versions" => parse_versions(it),
        "activate" => parse_shell_pos(it, "activate", |shell| Commands::Activate { shell }),
        "completions" => {
            parse_shell_pos(it, "completions", |shell| Commands::Completions { shell })
        }
        "__complete" => parse_complete(it),
        "hook-env" => parse_hook_env(it),
        "clean" => parse_clean(it),
        "cache" => parse_cache(it),
        other => Err(AppError::msg(format!(
            "unrecognized subcommand `{other}` (run `malm --help`)"
        ))),
    }
}

fn parse_help<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut target: Option<String> = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "--json" => it.json = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm help [COMMAND]\n\nPrint this message or the help of the given subcommand.\n"
                        .to_owned(),
                ));
            }
            _ => {
                if target.is_some() {
                    return Err(AppError::msg(format!("unexpected argument `{arg}`")));
                }
                target = Some(arg);
            }
        }
    }
    let Some(cmd) = target else {
        return Ok(SubOutcome::Help(MAIN_HELP.to_owned()));
    };
    if cmd == "help" {
        return Ok(SubOutcome::Help(
            "Usage: malm help [COMMAND]\n\nPrint this message or the help of the given subcommand.\n"
                .to_owned(),
        ));
    }
    let mut help_it = ArgIter::new([OsString::from("malm"), OsString::from("--help")].into_iter());
    parse_subcommand(&cmd, &mut help_it)
}

fn parse_init<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut luau = false;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm init [--luau]\n\nCreate a starter `malm.toml` (or `malm.luau` with `--luau`) in the current directory.\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--luau" => luau = true,
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Init { luau }))
}

fn parse_types<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut setup = false;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm types [--setup]\n\nPrint `@malm` Luau type definitions, or with `--setup` write `.malm/malm.luau` and configure `.luaurc` for Zed/VS Code/Neovim.\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--setup" => setup = true,
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Types { setup }))
}

fn parse_tasks<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut all = false;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm tasks [--all] [--json]\n\nList tasks declared in `malm.toml` or `malm.luau`.\n\nOptions:\n  -a, --all   Include private tasks\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "-a" | "--all" => all = true,
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Tasks { all }))
}

fn parse_run<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut out = RunArgs::default();
    let mut task: Option<String> = None;

    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "--" => {
                out.passthrough = it.rest_os();
                break;
            }
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm run [OPTIONS] [TASK] [ARGS...] [-- <PASSTHROUGH>...]\n\nRun a task (and its dependencies) inside the project's resolved environment.\nWith no TASK, runs the configured default task (`[settings].default_task`).\n\nOptions:\n      --dry-run   Print planned steps and commands without executing\n  -y, --yes       Skip interactive confirmation prompts\n      --no-deps   Run only the named task without its dependencies\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--dry-run" => out.dry_run = true,
            "-y" | "--yes" => out.yes = true,
            "--no-deps" => out.no_deps = true,
            s if s.starts_with('-') && task.is_none() => {
                return Err(AppError::msg(format!("unexpected option `{s}`")));
            }
            _ => {
                if task.is_none() {
                    task = Some(arg);
                } else {
                    out.args.push(arg);
                }
            }
        }
    }

    out.task = task;
    Ok(SubOutcome::Cmd(Commands::Run(out)))
}

fn parse_no_args<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    help: &str,
    cmd: Commands,
) -> Result<SubOutcome> {
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => return Ok(SubOutcome::Help(help.to_owned())),
            "--json" => it.json = true,
            other => return Err(AppError::msg(format!("unexpected argument `{other}`"))),
        }
    }
    Ok(SubOutcome::Cmd(cmd))
}

fn parse_use<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut specs = Vec::new();
    let mut lib = false;
    let mut backend = None;
    let mut global = false;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            specs.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm use [OPTIONS] <SPECS>...\n\nOptions:\n      --lib              Add packages under `[libraries]`\n      --backend <NAME>   Explicit backend override\n  -g, --global           Edit global config\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--lib" => lib = true,
            "-g" | "--global" => global = true,
            "--backend" => backend = Some(it.next_value("--backend")?),
            s if s.starts_with("--backend=") => {
                backend = s.strip_prefix("--backend=").map(ToOwned::to_owned);
            }
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!("unexpected option `{s}` for `use`")));
            }
            _ => specs.push(arg),
        }
    }
    if specs.is_empty() {
        return Err(AppError::msg(
            "`malm use` requires at least one package spec",
        ));
    }
    Ok(SubOutcome::Cmd(Commands::Use {
        specs,
        lib,
        backend,
        global,
    }))
}

fn parse_remove<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut names = Vec::new();
    let mut tool = false;
    let mut lib = false;
    let mut global = false;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            names.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm remove [OPTIONS] <NAMES>...\n\nOptions:\n      --tool      Only remove from `[tools]`\n      --lib       Only remove from `[libraries]`\n  -g, --global    Edit global config\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--tool" => tool = true,
            "--lib" => lib = true,
            "-g" | "--global" => global = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `remove`"
                )));
            }
            _ => names.push(arg),
        }
    }
    if tool && lib {
        return Err(AppError::msg("`--tool` and `--lib` cannot be combined"));
    }
    if names.is_empty() {
        return Err(AppError::msg(
            "`malm remove` requires at least one package name",
        ));
    }
    Ok(SubOutcome::Cmd(Commands::Remove {
        names,
        tool,
        lib,
        global,
    }))
}

fn parse_update<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut packages = Vec::new();
    let mut positional_only = false;
    while let Some(arg) = it.next_str()? {
        if positional_only {
            packages.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm update [PACKAGES]...\n\nRe-resolve version prefixes against backend indexes and rebuild.\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `update`"
                )));
            }
            _ => packages.push(arg),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Update { packages }))
}

fn parse_shell<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut specs = Vec::new();
    let mut lib = false;
    let mut backend = None;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            specs.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm shell [OPTIONS] <SPECS>...\n\nOptions:\n      --lib              Treat specs as `[libraries]`\n      --backend <NAME>   Explicit backend override\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--lib" => lib = true,
            "--backend" => backend = Some(it.next_value("--backend")?),
            s if s.starts_with("--backend=") => {
                backend = s.strip_prefix("--backend=").map(ToOwned::to_owned);
            }
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `shell`"
                )));
            }
            _ => specs.push(arg),
        }
    }
    if specs.is_empty() {
        return Err(AppError::msg(
            "`malm shell` requires at least one package spec",
        ));
    }
    Ok(SubOutcome::Cmd(Commands::Shell {
        specs,
        lib,
        backend,
    }))
}

fn parse_x<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut specs = Vec::new();
    let mut lib = false;
    let mut backend = None;
    let mut cmd = Vec::new();

    while let Some(raw) = it.next_os() {
        if raw == "--" {
            cmd = it.rest_os();
            break;
        }
        let arg = raw
            .into_string()
            .map_err(|bad| AppError::msg(format!("invalid UTF-8 argument: `{}`", bad.display())))?;
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm x [OPTIONS] <SPECS>... -- <CMD>...\n\nOptions:\n      --lib              Treat specs as `[libraries]`\n      --backend <NAME>   Explicit backend override\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--lib" => lib = true,
            "--backend" => backend = Some(it.next_value("--backend")?),
            s if s.starts_with("--backend=") => {
                backend = s.strip_prefix("--backend=").map(ToOwned::to_owned);
            }
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!("unexpected option `{s}` for `x`")));
            }
            _ => specs.push(arg),
        }
    }
    if specs.is_empty() {
        return Err(AppError::msg("`malm x` requires at least one package spec"));
    }
    if cmd.is_empty() {
        return Err(AppError::msg("`malm x` requires `-- <command> [args...]`"));
    }
    Ok(SubOutcome::Cmd(Commands::X {
        specs,
        lib,
        backend,
        cmd,
    }))
}

fn parse_search<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut query = None;
    let mut backend = None;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            if query.is_none() {
                query = Some(arg);
                continue;
            }
            return Err(AppError::msg(format!("unexpected argument `{arg}`")));
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm search [OPTIONS] <QUERY>\n\nOptions:\n      --backend <NAME>   Explicit backend override\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--backend" => backend = Some(it.next_value("--backend")?),
            s if s.starts_with("--backend=") => {
                backend = s.strip_prefix("--backend=").map(ToOwned::to_owned);
            }
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `search`"
                )));
            }
            _ if query.is_none() => query = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    let query = query.ok_or_else(|| AppError::msg("`malm search` requires a query"))?;
    Ok(SubOutcome::Cmd(Commands::Search { query, backend }))
}

fn parse_versions<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut package = None;
    let mut backend = None;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            if package.is_none() {
                package = Some(arg);
                continue;
            }
            return Err(AppError::msg(format!("unexpected argument `{arg}`")));
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm versions [OPTIONS] <PACKAGE>\n\nOptions:\n      --backend <NAME>   Explicit backend override\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--backend" => backend = Some(it.next_value("--backend")?),
            s if s.starts_with("--backend=") => {
                backend = s.strip_prefix("--backend=").map(ToOwned::to_owned);
            }
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `versions`"
                )));
            }
            _ if package.is_none() => package = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    let package =
        package.ok_or_else(|| AppError::msg("`malm versions` requires a package name"))?;
    Ok(SubOutcome::Cmd(Commands::Versions { package, backend }))
}

fn parse_explain<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut topic = None;
    let mut positional_only = false;

    while let Some(arg) = it.next_str()? {
        if positional_only {
            if topic.is_none() {
                topic = Some(arg);
                continue;
            }
            return Err(AppError::msg(format!("unexpected argument `{arg}`")));
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm explain [TOPIC]\n\nShow field and API documentation for malm configs and scripts (like `kubectl explain`).\nRun `malm explain` with no topic to list all topics.\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `explain`"
                )));
            }
            _ if topic.is_none() => topic = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    Ok(SubOutcome::Cmd(Commands::Explain { topic }))
}

fn parse_validate<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut backend = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm validate [OPTIONS]\n\nValidate configs, Luau types, task DAG, backend compatibility, host readiness, and lockfile checksums.\n\nOptions:\n      --backend <NAME>   Test compatibility against a specific backend (`nix`, `aqua`)\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--backend" => backend = Some(it.next_value("--backend")?),
            s if s.starts_with("--backend=") => {
                backend = s.strip_prefix("--backend=").map(ToOwned::to_owned);
            }
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `validate`"
                )));
            }
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `validate`"
                )));
            }
        }
    }
    Ok(SubOutcome::Cmd(Commands::Validate { backend }))
}

fn parse_shell_pos<I: Iterator<Item = OsString>>(
    it: &mut ArgIter<I>,
    name: &str,
    build: impl FnOnce(Shell) -> Commands,
) -> Result<SubOutcome> {
    let mut shell_arg = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(format!(
                    "Usage: malm {name} <bash|zsh|fish>\n"
                )));
            }
            "--json" => it.json = true,
            s if s.starts_with('-') => {
                return Err(AppError::msg(format!(
                    "unexpected option `{s}` for `{name}`"
                )));
            }
            _ if shell_arg.is_none() => shell_arg = Some(arg),
            _ => return Err(AppError::msg(format!("unexpected argument `{arg}`"))),
        }
    }
    let raw = shell_arg.ok_or_else(|| {
        AppError::msg(format!(
            "`malm {name}` requires a shell (`bash`, `zsh`, or `fish`)"
        ))
    })?;
    let shell: Shell = raw.parse().map_err(AppError::msg)?;
    Ok(SubOutcome::Cmd(build(shell)))
}

fn parse_hook_env<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut shell_arg = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm hook-env --shell <bash|zsh|fish>\n".to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--shell" => shell_arg = Some(it.next_value("--shell")?),
            s if s.starts_with("--shell=") => {
                shell_arg = s.strip_prefix("--shell=").map(ToOwned::to_owned);
            }
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `hook-env`"
                )));
            }
        }
    }
    let raw = shell_arg
        .ok_or_else(|| AppError::msg("`malm hook-env` requires `--shell <bash|zsh|fish>`"))?;
    let shell: Shell = raw.parse().map_err(AppError::msg)?;
    Ok(SubOutcome::Cmd(Commands::HookEnv { shell }))
}

fn parse_clean<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut args = CleanArgs::default();
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm clean [OPTIONS]\n\nOptions:\n      --dry-run             Preview without deleting\n      --all                 Clean all non-ignored caches and index files\n      --stale               Clean stale project caches\n      --ephemeral           Clean ephemeral `shell`/`x` caches\n      --older-than <DUR>    Clean envs unused for longer than duration\n      --index               Clean cached index files\n      --repo <PATH>         Restrict cleanup to repo prefix (repeatable)\n      --ignore <PATH>       Protect repo prefix from cleanup (repeatable)\n      --nix-gc              Run `nix-collect-garbage` after unpinning\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "--dry-run" => args.dry_run = true,
            "--all" => args.all = true,
            "--stale" => args.stale = true,
            "--ephemeral" => args.ephemeral = true,
            "--index" => args.index = true,
            "--nix-gc" => args.nix_gc = true,
            "--older-than" => args.older_than = Some(it.next_value("--older-than")?),
            s if s.starts_with("--older-than=") => {
                args.older_than = s.strip_prefix("--older-than=").map(ToOwned::to_owned);
            }
            "--repo" => args.repos.push(it.next_value("--repo")?),
            s if s.starts_with("--repo=") => {
                if let Some(val) = s.strip_prefix("--repo=") {
                    args.repos.push(val.to_owned());
                }
            }
            "--ignore" => args.ignore.push(it.next_value("--ignore")?),
            s if s.starts_with("--ignore=") => {
                if let Some(val) = s.strip_prefix("--ignore=") {
                    args.ignore.push(val.to_owned());
                }
            }
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `clean`"
                )));
            }
        }
    }
    Ok(SubOutcome::Cmd(Commands::Clean(args)))
}

fn parse_cache<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let mut action = None;
    while let Some(arg) = it.next_str()? {
        match arg.as_str() {
            "-h" | "--help" => {
                return Ok(SubOutcome::Help(
                    "Usage: malm cache <COMMAND>\n\nCommands:\n  gc  Remove broken or superseded env cache entries and orphaned GC roots\n"
                        .to_owned(),
                ));
            }
            "--json" => it.json = true,
            "gc" if action.is_none() => action = Some(CacheAction::Gc),
            other => {
                return Err(AppError::msg(format!(
                    "unexpected argument `{other}` for `cache` (expected `gc`)"
                )));
            }
        }
    }
    let action = action.ok_or_else(|| AppError::msg("`malm cache` requires subcommand `gc`"))?;
    Ok(SubOutcome::Cmd(Commands::Cache { action }))
}

fn parse_complete<I: Iterator<Item = OsString>>(it: &mut ArgIter<I>) -> Result<SubOutcome> {
    let Some(kind) = it.next_str()? else {
        return Err(AppError::msg(
            "`malm __complete` requires a target (`tasks`, `task-args`, or `packages`)",
        ));
    };
    match kind.as_str() {
        "-h" | "--help" => Ok(SubOutcome::Help(
            "Usage: malm __complete <tasks|task-args|packages> [ARGS...]\n\nInternal helper for dynamic shell tab completions.\n"
                .to_owned(),
        )),
        "tasks" => {
            if let Some(arg) = it.next_str()? {
                return Err(AppError::msg(format!(
                    "unexpected argument `{arg}` for `__complete tasks`"
                )));
            }
            Ok(SubOutcome::Cmd(Commands::Complete(CompleteKind::Tasks)))
        }
        "task-args" => {
            let task = it.next_str()?.ok_or_else(|| {
                AppError::msg("`malm __complete task-args` requires a task name")
            })?;
            let mut cur = String::new();
            let mut prior = Vec::new();
            let mut positional_only = false;
            while let Some(arg) = it.next_str()? {
                if positional_only {
                    prior.push(arg);
                    continue;
                }
                match arg.as_str() {
                    "--" => positional_only = true,
                    "--cur" => cur = it.next_value("--cur")?,
                    s if s.starts_with("--cur=") => {
                        if let Some(val) = s.strip_prefix("--cur=") {
                            val.clone_into(&mut cur);
                        }
                    }
                    _ => prior.push(arg),
                }
            }
            Ok(SubOutcome::Cmd(Commands::Complete(
                CompleteKind::TaskArgs { task, cur, prior },
            )))
        }
        "packages" => {
            let mut tool = false;
            let mut lib = false;
            while let Some(arg) = it.next_str()? {
                match arg.as_str() {
                    "--tool" => tool = true,
                    "--lib" => lib = true,
                    other => {
                        return Err(AppError::msg(format!(
                            "unexpected argument `{other}` for `__complete packages`"
                        )));
                    }
                }
            }
            Ok(SubOutcome::Cmd(Commands::Complete(
                CompleteKind::Packages { tool, lib },
            )))
        }
        other => Err(AppError::msg(format!(
            "unknown `__complete` target `{other}` (expected `tasks`, `task-args`, or `packages`)"
        ))),
    }
}

/// Shell tab-completion scripts for bash, zsh, and fish (replaces `clap_complete`).
pub(crate) fn render_completions(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => BASH_COMPLETIONS,
        Shell::Zsh => ZSH_COMPLETIONS,
        Shell::Fish => FISH_COMPLETIONS,
    }
}

const BASH_COMPLETIONS: &str = r#"_malm() {
    local cur prev words cword
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    local cmds="init use remove install update list run tasks check validate types explain shell x search versions activate completions hook-env doctor clean cache help"
    if [[ ${COMP_CWORD} -eq 1 ]]; then
        COMPREPLY=( $(compgen -W "${cmds} --json --skill --help --version" -- "${cur}") )
        return 0
    fi
    case "${COMP_WORDS[1]}" in
        init)
            COMPREPLY=( $(compgen -W "--luau --json" -- "${cur}") )
            ;;
        run)
            local task="" seen_dd=0 i w
            local -a prior=()
            for ((i = 2; i < COMP_CWORD; i++)); do
                w="${COMP_WORDS[i]}"
                if [[ "$w" == "--" ]]; then
                    seen_dd=1
                    break
                elif [[ -z "$task" ]]; then
                    case "$w" in
                        --dry-run|-y|--yes|--no-deps|--json|-*) ;;
                        *) task="$w" ;;
                    esac
                else
                    prior+=("$w")
                fi
            done
            if [[ $seen_dd -eq 1 ]]; then
                return 0
            elif [[ -z "$task" ]]; then
                if [[ "$cur" == -* ]]; then
                    COMPREPLY=( $(compgen -W "--dry-run -y --yes --no-deps --json" -- "${cur}") )
                else
                    local tasks
                    tasks="$(malm __complete tasks 2>/dev/null | cut -f1)"
                    COMPREPLY=( $(compgen -W "${tasks}" -- "${cur}") )
                fi
            else
                local targs
                targs="$(malm __complete task-args "${task}" --cur "${cur}" -- "${prior[@]}" 2>/dev/null | cut -f1)"
                COMPREPLY=( $(compgen -W "${targs}" -- "${cur}") )
            fi
            ;;
        tasks)
            COMPREPLY=( $(compgen -W "-a --all --json" -- "${cur}") )
            ;;
        types)
            COMPREPLY=( $(compgen -W "--setup --json" -- "${cur}") )
            ;;
        explain)
            COMPREPLY=( $(compgen -W "malm.luau malm.luau.task malm.luau.ctx malm.luau.ctx.fs malm.luau.ctx.path malm.luau.ctx.json malm.luau.ctx.style malm.luau.ctx.ui malm.toml backends cache env gc versions luau task ctx ctx.fs ctx.path ctx.json ctx.style ctx.ui fs path json style ui toml --json" -- "${cur}") )
            ;;
        validate)
            COMPREPLY=( $(compgen -W "--backend --json" -- "${cur}") )
            ;;
        help)
            COMPREPLY=( $(compgen -W "${cmds}" -- "${cur}") )
            ;;
        activate|completions)
            COMPREPLY=( $(compgen -W "bash zsh fish" -- "${cur}") )
            ;;
        cache)
            COMPREPLY=( $(compgen -W "gc" -- "${cur}") )
            ;;
        use)
            COMPREPLY=( $(compgen -W "--lib --backend --global -g --json" -- "${cur}") )
            ;;
        remove)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--tool --lib --global -g --json" -- "${cur}") )
            else
                local -a pkg_flags=()
                local i w
                for ((i = 2; i < COMP_CWORD; i++)); do
                    w="${COMP_WORDS[i]}"
                    case "$w" in
                        --tool) pkg_flags=(--tool) ;;
                        --lib) pkg_flags=(--lib) ;;
                    esac
                done
                local pkgs
                pkgs="$(malm __complete packages "${pkg_flags[@]}" 2>/dev/null | cut -f1)"
                COMPREPLY=( $(compgen -W "${pkgs}" -- "${cur}") )
            fi
            ;;
        update)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--json" -- "${cur}") )
            else
                local pkgs
                pkgs="$(malm __complete packages 2>/dev/null | cut -f1)"
                COMPREPLY=( $(compgen -W "${pkgs}" -- "${cur}") )
            fi
            ;;
        shell|x)
            COMPREPLY=( $(compgen -W "--lib --backend --json" -- "${cur}") )
            ;;
        search|versions)
            COMPREPLY=( $(compgen -W "--backend --json" -- "${cur}") )
            ;;
        clean)
            COMPREPLY=( $(compgen -W "--dry-run --all --stale --ephemeral --older-than --index --repo --ignore --nix-gc --json" -- "${cur}") )
            ;;
    esac
}
complete -F _malm -o bashdefault -o default malm
"#;

const ZSH_COMPLETIONS: &str = r#"#compdef malm

_malm_complete() {
    local tag="$1" title="$2"
    shift 2
    local -a items
    local val desc
    while IFS=$'\t' read -r val desc; do
        [[ -z "$val" ]] && continue
        if [[ -n "$desc" ]]; then
            items+=("${val//:/\\:}:${desc}")
        else
            items+=("${val//:/\\:}")
        fi
    done < <(malm __complete "$@" 2>/dev/null)
    (( ${#items} )) && _describe -t "$tag" "$title" items
}

_malm_packages() {
    local -a pkg_flags=()
    if (( $words[(Ie)--tool] )); then
        pkg_flags+=(--tool)
    elif (( $words[(Ie)--lib] )); then
        pkg_flags+=(--lib)
    fi
    _malm_complete packages 'configured package' packages "${pkg_flags[@]}"
}

_malm() {
    local context state state_descr line
    local -A opt_args
    local -a commands
    commands=(
        'init:Create a starter malm.toml or malm.luau'
        'use:Add or update tools or libraries'
        'remove:Remove tools or libraries'
        'install:Resolve and realize environment'
        'update:Re-resolve version prefixes and rebuild'
        'list:List active tools and libraries'
        'run:Run a project task'
        'tasks:List project tasks'
        'check:Validate configs and typecheck malm.luau'
        'validate:Validate backend compatibility, host readiness, and lockfile checksums'
        'types:Print malm.d.luau for luau-lsp'
        'explain:Show docs for malm.luau, malm.toml, task, ctx, and more'
        'shell:Launch an ephemeral subshell'
        'x:Run a one-off command in an ephemeral env'
        'search:Search a backend package index'
        'versions:List available versions for a package'
        'activate:Print shell activation hook'
        'completions:Generate shell completion scripts'
        'hook-env:Internal prompt hook'
        'doctor:Inspect configs, cache, and active env'
        'clean:Clean cached environments and GC roots'
        'cache:Manage local cache'
        'help:Print help for malm or a subcommand'
    )
    _arguments -C \
        '--json[Emit machine-readable JSON]' \
        '--skill[Print agent skill manual]' \
        '(-h --help)'{-h,--help}'[Print help]' \
        '(-V --version)'{-V,--version}'[Print version]' \
        '1:command:->cmd' \
        '*::arg:->args'

    case "$state" in
        cmd)
            _describe -t commands 'malm command' commands
            ;;
        args)
            case "$words[1]" in
                init)
                    _arguments '--luau[Create starter malm.luau]'
                    ;;
                run)
                    local task="" seen_dd=0 i w
                    local -a prior=()
                    for ((i = 2; i < CURRENT; i++)); do
                        w="$words[i]"
                        if [[ "$w" == "--" ]]; then
                            seen_dd=1
                            break
                        elif [[ -z "$task" ]]; then
                            case "$w" in
                                --dry-run|-y|--yes|--no-deps|--json|-*) ;;
                                *) task="$w" ;;
                            esac
                        else
                            prior+=("$w")
                        fi
                    done
                    if (( seen_dd )); then
                        _files
                    elif [[ -z "$task" ]]; then
                        if [[ "$words[CURRENT]" == -* ]]; then
                            _arguments \
                                '--dry-run[Preview steps without executing]' \
                                '(-y --yes)'{-y,--yes}'[Skip confirmation prompts]' \
                                '--no-deps[Skip task dependencies]' \
                                '--json[Emit machine-readable JSON]'
                        else
                            _malm_complete tasks 'malm task' tasks
                        fi
                    else
                        _malm_complete task-args 'task argument' task-args "$task" --cur "$words[CURRENT]" -- "${prior[@]}"
                    fi
                    ;;
                tasks)
                    _arguments '(-a --all)'{-a,--all}'[Include private tasks]'
                    ;;
                types)
                    _arguments '--setup[Write .malm/malm.luau and configure .luaurc]'
                    ;;
                remove)
                    _arguments \
                        '--tool[Only remove from tools]' \
                        '--lib[Only remove from libraries]' \
                        '(-g --global)'{-g,--global}'[Edit global config]' \
                        '--json[Emit machine-readable JSON]' \
                        '*:package:_malm_packages'
                    ;;
                update)
                    _arguments \
                        '--json[Emit machine-readable JSON]' \
                        '*:package:_malm_packages'
                    ;;
                explain)
                    _values 'topic' malm.luau malm.luau.task malm.luau.ctx malm.luau.ctx.fs malm.luau.ctx.path malm.luau.ctx.json malm.luau.ctx.style malm.luau.ctx.ui malm.toml backends cache env gc versions luau task ctx ctx.fs ctx.path ctx.json ctx.style ctx.ui fs path json style ui toml
                    ;;
                validate)
                    _arguments '--backend[Test compatibility against backend]:backend:(nix aqua)'
                    ;;
                help)
                    _describe -t commands 'malm command' commands
                    ;;
                activate|completions)
                    _values 'shell' bash zsh fish
                    ;;
                cache)
                    _values 'action' gc
                    ;;
                clean)
                    _arguments \
                        '--dry-run[Preview without deleting]' \
                        '--all[Clean all caches]' \
                        '--stale[Clean stale project caches]' \
                        '--ephemeral[Clean ephemeral caches]' \
                        '--older-than[Clean envs unused for longer than duration]:duration:' \
                        '--index[Clean index files]' \
                        '*--repo[Restrict to repo path]:path:_files -/' \
                        '*--ignore[Protect repo path]:path:_files -/' \
                        '--nix-gc[Run nix-collect-garbage]'
                    ;;
            esac
            ;;
    esac
}

compdef _malm malm
"#;

const FISH_COMPLETIONS: &str = r#"function __fish_malm_run_complete
    set -l tokens (commandline -opc)
    set -l cur (commandline -ct)
    set -l seen_run 0
    set -l task ''
    set -l prior
    for tok in $tokens[2..]
        if test $seen_run -eq 0
            if test "$tok" = run
                set seen_run 1
            end
            continue
        end
        if test "$tok" = --
            return
        end
        if test -z "$task"
            switch $tok
                case '-*'
                    continue
                case '*'
                    set task $tok
            end
        else
            set -a prior $tok
        end
    end
    if test -z "$task"
        malm __complete tasks 2>/dev/null
    else
        malm __complete task-args $task --cur $cur -- $prior 2>/dev/null
    end
end

function __fish_malm_packages
    set -l tokens (commandline -opc)
    set -l flags
    if contains -- --tool $tokens
        set -a flags --tool
    else if contains -- --lib $tokens
        set -a flags --lib
    end
    malm __complete packages $flags 2>/dev/null
end

complete -c malm -f
complete -c malm -n '__fish_use_subcommand' -a 'init' -d 'Create a starter malm.toml or malm.luau'
complete -c malm -n '__fish_use_subcommand' -a 'use' -d 'Add or update tools or libraries'
complete -c malm -n '__fish_use_subcommand' -a 'remove' -d 'Remove tools or libraries'
complete -c malm -n '__fish_use_subcommand' -a 'install' -d 'Resolve and realize environment'
complete -c malm -n '__fish_use_subcommand' -a 'update' -d 'Re-resolve version prefixes and rebuild'
complete -c malm -n '__fish_use_subcommand' -a 'list' -d 'List active tools and libraries'
complete -c malm -n '__fish_use_subcommand' -a 'run' -d 'Run a project task'
complete -c malm -n '__fish_use_subcommand' -a 'tasks' -d 'List project tasks'
complete -c malm -n '__fish_use_subcommand' -a 'check' -d 'Validate configs and typecheck malm.luau'
complete -c malm -n '__fish_use_subcommand' -a 'validate' -d 'Validate backend compatibility, host readiness, and lockfile checksums'
complete -c malm -n '__fish_use_subcommand' -a 'types' -d 'Print malm.d.luau for luau-lsp'
complete -c malm -n '__fish_use_subcommand' -a 'explain' -d 'Show docs for malm.luau, malm.toml, task, ctx, and more'
complete -c malm -n '__fish_use_subcommand' -a 'help' -d 'Print help for malm or a subcommand'
complete -c malm -n '__fish_use_subcommand' -a 'shell' -d 'Launch an ephemeral subshell'
complete -c malm -n '__fish_use_subcommand' -a 'x' -d 'Run a one-off command in an ephemeral env'
complete -c malm -n '__fish_use_subcommand' -a 'search' -d 'Search a backend package index'
complete -c malm -n '__fish_use_subcommand' -a 'versions' -d 'List available versions'
complete -c malm -n '__fish_use_subcommand' -a 'activate' -d 'Print shell activation hook'
complete -c malm -n '__fish_use_subcommand' -a 'completions' -d 'Generate shell completions'
complete -c malm -n '__fish_use_subcommand' -a 'doctor' -d 'Inspect configs, cache, and active env'
complete -c malm -n '__fish_use_subcommand' -a 'clean' -d 'Clean cached environments and GC roots'
complete -c malm -n '__fish_use_subcommand' -a 'cache' -d 'Manage local cache'
complete -c malm -n '__fish_seen_subcommand_from init' -l luau -d 'Create starter malm.luau'
complete -c malm -n '__fish_seen_subcommand_from run' -l dry-run -d 'Preview steps without executing'
complete -c malm -n '__fish_seen_subcommand_from run' -s y -l yes -d 'Skip confirmation prompts'
complete -c malm -n '__fish_seen_subcommand_from run' -l no-deps -d 'Skip task dependencies'
complete -c malm -n '__fish_seen_subcommand_from run' -a '(__fish_malm_run_complete)'
complete -c malm -n '__fish_seen_subcommand_from tasks' -s a -l all -d 'Include private tasks'
complete -c malm -n '__fish_seen_subcommand_from types' -l setup -d 'Write .malm/malm.luau and configure .luaurc'
complete -c malm -n '__fish_seen_subcommand_from explain' -a 'malm.luau malm.luau.task malm.luau.ctx malm.luau.ctx.fs malm.luau.ctx.path malm.luau.ctx.json malm.luau.ctx.style malm.luau.ctx.ui malm.toml backends cache env gc versions luau task ctx ctx.fs ctx.path ctx.json ctx.style ctx.ui fs path json style ui toml'
complete -c malm -n '__fish_seen_subcommand_from validate' -l backend -x -a 'nix aqua' -d 'Test compatibility against backend'
complete -c malm -n '__fish_seen_subcommand_from help' -a 'init use remove install update list run tasks check validate types explain shell x search versions activate completions doctor clean cache help'
complete -c malm -n '__fish_seen_subcommand_from activate completions' -a 'bash zsh fish'
complete -c malm -n '__fish_seen_subcommand_from cache' -a 'gc'
complete -c malm -n '__fish_seen_subcommand_from use shell x' -l lib -d 'Treat specs as libraries'
complete -c malm -n '__fish_seen_subcommand_from use remove' -s g -l global -d 'Edit global config'
complete -c malm -n '__fish_seen_subcommand_from remove' -l tool -d 'Only remove from tools'
complete -c malm -n '__fish_seen_subcommand_from remove' -l lib -d 'Only remove from libraries'
complete -c malm -n '__fish_seen_subcommand_from remove' -a '(__fish_malm_packages)'
complete -c malm -n '__fish_seen_subcommand_from update' -a '(malm __complete packages 2>/dev/null)'
complete -c malm -n '__fish_seen_subcommand_from clean' -l dry-run -d 'Preview without deleting'
complete -c malm -n '__fish_seen_subcommand_from clean' -l all -d 'Clean all caches'
complete -c malm -n '__fish_seen_subcommand_from clean' -l stale -d 'Clean stale project caches'
complete -c malm -n '__fish_seen_subcommand_from clean' -l ephemeral -d 'Clean ephemeral caches'
complete -c malm -n '__fish_seen_subcommand_from clean' -l index -d 'Clean index files'
complete -c malm -n '__fish_seen_subcommand_from clean' -l nix-gc -d 'Run nix-collect-garbage'
"#;

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{ParseOutcome, parse_args};

    fn parse(args: &[&str]) -> crate::output::Result<super::Cli> {
        match parse_args(args.iter().map(OsString::from))? {
            ParseOutcome::Run(cli) => Ok(cli),
            ParseOutcome::Print(text) => Err(crate::output::AppError::msg(text)),
        }
    }

    #[test]
    fn parses_skill_and_json_flags() {
        let skill = parse(&["malm", "--skill"]).unwrap();
        assert!(skill.skill);
        assert!(skill.command.is_none());

        assert!(parse(&["malm", "--skill", "--json"]).is_err());
        assert!(parse(&["malm", "--skill", "doctor"]).is_err());

        let doctor_json = parse(&["malm", "--json", "doctor"]).unwrap();
        assert!(doctor_json.json);
        assert!(doctor_json.command.is_some());

        let trailing_json = parse(&["malm", "doctor", "--json"]).unwrap();
        assert!(trailing_json.json);
    }

    #[test]
    fn parses_subcommands_flags_and_errors() {
        use malm_core::shell::Shell;

        assert!(matches!(
            parse_args(["malm", "--help"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.contains("Usage: malm")
        ));
        assert!(matches!(
            parse_args(["malm", "-V"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.starts_with("malm ")
        ));

        let hook = parse(&["malm", "hook-env", "--shell=zsh"]).unwrap();
        assert!(matches!(
            hook.command,
            Some(super::Commands::HookEnv { shell: Shell::Zsh })
        ));

        let clean = parse(&[
            "malm",
            "clean",
            "--dry-run",
            "--stale",
            "--older-than=7d",
            "--repo",
            "/a",
            "--repo=/b",
            "--ignore=/c",
            "--nix-gc",
        ])
        .unwrap();
        match clean.command {
            Some(super::Commands::Clean(args)) => {
                assert!(args.dry_run && args.stale && args.nix_gc);
                assert_eq!(args.older_than.as_deref(), Some("7d"));
                assert_eq!(args.repos, vec!["/a", "/b"]);
                assert_eq!(args.ignore, vec!["/c"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let search = parse(&["malm", "search", "--backend=nix", "--", "-foo"]).unwrap();
        assert!(matches!(
            search.command,
            Some(super::Commands::Search { query, backend })
                if query == "-foo" && backend.as_deref() == Some("nix")
        ));

        assert!(parse(&["malm", "remove", "--tool", "--lib", "rg"]).is_err());
        assert!(parse(&["malm", "use"]).is_err());
        assert!(parse(&["malm", "x", "rg"]).is_err());
        assert!(parse(&["malm", "cache", "unknown"]).is_err());
    }

    #[test]
    fn parses_tasks_list_and_help_commands() {
        let init_luau = parse(&["malm", "init", "--luau"]).unwrap();
        assert!(matches!(
            init_luau.command,
            Some(super::Commands::Init { luau: true })
        ));

        let run_cmd = parse(&[
            "malm",
            "run",
            "--dry-run",
            "--yes",
            "--no-deps",
            "build",
            "release",
            "--",
            "--nocapture",
        ])
        .unwrap();
        match run_cmd.command {
            Some(super::Commands::Run(args)) => {
                assert_eq!(args.task.as_deref(), Some("build"));
                assert_eq!(args.args, vec!["release"]);
                assert!(args.dry_run && args.yes && args.no_deps);
                assert_eq!(args.passthrough, vec![OsString::from("--nocapture")]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let default_run = parse(&["malm", "run", "--dry-run", "--", "--flag"]).unwrap();
        match default_run.command {
            Some(super::Commands::Run(args)) => {
                assert!(args.task.is_none());
                assert!(args.dry_run);
                assert_eq!(args.args, Vec::<String>::new());
                assert_eq!(args.passthrough, vec![OsString::from("--flag")]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let tasks_all = parse(&["malm", "tasks", "--all", "--json"]).unwrap();
        assert!(tasks_all.json);
        assert!(matches!(
            tasks_all.command,
            Some(super::Commands::Tasks { all: true })
        ));
        assert!(matches!(
            parse(&["malm", "check"]).unwrap().command,
            Some(super::Commands::Check)
        ));
        assert!(matches!(
            parse(&["malm", "types"]).unwrap().command,
            Some(super::Commands::Types { setup: false })
        ));
        assert!(matches!(
            parse(&["malm", "types", "--setup"]).unwrap().command,
            Some(super::Commands::Types { setup: true })
        ));
        assert!(matches!(
            parse(&["malm", "explain"]).unwrap().command,
            Some(super::Commands::Explain { topic: None })
        ));
        let explain_topic = parse(&["malm", "explain", "ctx.fs", "--json"]).unwrap();
        assert!(explain_topic.json);
        assert!(matches!(
            explain_topic.command,
            Some(super::Commands::Explain { topic }) if topic.as_deref() == Some("ctx.fs")
        ));
        assert!(matches!(
            parse(&["malm", "list"]).unwrap().command,
            Some(super::Commands::List)
        ));
        assert!(matches!(
            parse(&["malm", "ls", "--json"]).unwrap().command,
            Some(super::Commands::List)
        ));
        assert!(matches!(
            parse_args(["malm", "help"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.starts_with("Usage: malm")
        ));
        assert!(matches!(
            parse_args(["malm", "help", "run"].into_iter().map(OsString::from)).unwrap(),
            ParseOutcome::Print(text) if text.starts_with("Usage: malm run")
        ));
    }

    #[test]
    fn parses_internal_complete_subcommand() {
        assert!(matches!(
            parse(&["malm", "__complete", "tasks"]).unwrap().command,
            Some(super::Commands::Complete(super::CompleteKind::Tasks))
        ));
        assert!(matches!(
            parse(&["malm", "__complete", "packages", "--tool"])
                .unwrap()
                .command,
            Some(super::Commands::Complete(super::CompleteKind::Packages {
                tool: true,
                lib: false,
            }))
        ));
        assert!(matches!(
            parse(&[
                "malm",
                "__complete",
                "task-args",
                "deploy",
                "--cur",
                "env=",
                "--",
                "region=us",
            ])
            .unwrap()
            .command,
            Some(super::Commands::Complete(super::CompleteKind::TaskArgs {
                task,
                cur,
                prior,
            })) if task == "deploy" && cur == "env=" && prior == ["region=us"]
        ));
    }
}
