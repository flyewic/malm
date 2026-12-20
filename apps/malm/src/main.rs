//! `malm` CLI: fast, Nix-backed dev environment manager with pluggable backends.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "CLI binary output")]

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use malm_backend::BackendRegistry;
use malm_backend_nix::NixBackend;
use malm_core::config::CONFIG_FILENAME;
use malm_core::env::{EnvMutation, EnvPatch, apply_mutations, compute_transition};
use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::version::PackageSpec;
use malm_engine::discovery::find_nearest_config;
use malm_engine::paths::MalmPaths;
use malm_engine::{ConfigTarget, EMPTY_HASH_PREFIX, Engine, FAILED_HASH_PREFIX, MISS_HASH_PREFIX};

#[derive(Debug, Parser)]
#[command(
    name = "malm",
    version,
    about = "Fast, Nix-backed dev environment manager with pluggable backends"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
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
    /// Internal hot-path hook called by `malm activate` on `cd` / prompt.
    HookEnv {
        /// Target shell (`bash`, `zsh`, or `fish`).
        #[arg(long)]
        shell: Shell,
    },
    /// Inspect discovered configs, cache status, and active environment.
    Doctor,
    /// Manage the local environment cache and GC roots.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(Debug, Subcommand)]
enum CacheAction {
    /// Remove broken or superseded env cache entries and orphaned GC roots.
    Gc,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("malm: {}", describe(&err));
            ExitCode::FAILURE
        }
    }
}

/// Joins an error with its causes, skipping causes the message already spells out.
fn describe(err: &anyhow::Error) -> String {
    let mut message = err.to_string();
    for cause in err.chain().skip(1) {
        let cause = cause.to_string();
        if !message.contains(&cause) {
            message.push_str(": ");
            message.push_str(&cause);
        }
    }
    message
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let paths = MalmPaths::discover();

    // Lazily initialize backends so `hook-env` no-ops/cache-hits never construct HTTP/TLS clients.
    let engine = Engine::with_lazy_registry(paths, |cache_dir| {
        let mut registry = BackendRegistry::new();
        match NixBackend::with_nixhub(cache_dir) {
            Ok(nix) => registry.register(Box::new(nix)),
            Err(err) => eprintln!("malm: warning: {err}"),
        }
        registry
    });

    match cli.command {
        Commands::Init => cmd_init(),
        Commands::Use {
            specs,
            lib,
            backend,
            global,
        } => cmd_use(
            &engine,
            &specs,
            kind(lib),
            backend.as_deref(),
            target(global),
        ),
        Commands::Remove {
            names,
            tool,
            lib,
            global,
        } => {
            let filter = if tool {
                Some(PackageKind::Tool)
            } else if lib {
                Some(PackageKind::Library)
            } else {
                None
            };
            cmd_remove(&engine, &names, filter, target(global))
        }
        Commands::Install => {
            let summary = engine.install(&current_dir()?)?;
            print_summary("installed", &summary)
        }
        Commands::Update { packages } => {
            let summary = engine.update(&current_dir()?, &packages)?;
            print_summary("updated", &summary)
        }
        Commands::Shell {
            specs,
            lib,
            backend,
        } => cmd_ephemeral(&engine, &specs, kind(lib), backend.as_deref(), None),
        Commands::X {
            specs,
            lib,
            backend,
            cmd,
        } => cmd_ephemeral(&engine, &specs, kind(lib), backend.as_deref(), Some(&cmd)),
        Commands::Search { query, backend } => cmd_search(&engine, backend.as_deref(), &query),
        Commands::Versions { package, backend } => {
            let mut versions = engine.versions(backend.as_deref(), &package)?.join("\n");
            if !versions.is_empty() {
                versions.push('\n');
            }
            print_out(&versions)
        }
        Commands::Activate { shell } => {
            let exe = env::args()
                .next()
                .filter(|arg| Path::new(arg).is_absolute())
                .or_else(|| {
                    env::current_exe()
                        .ok()
                        .and_then(|p| p.into_os_string().into_string().ok())
                })
                .unwrap_or_else(|| "malm".to_owned());
            print_out(&render_activate(shell, &exe))
        }
        Commands::HookEnv { shell } => cmd_hook_env(&engine, shell),
        Commands::Doctor => cmd_doctor(&engine),
        Commands::Cache {
            action: CacheAction::Gc,
        } => {
            let report = engine.cache_gc()?;
            print_out(&format!(
                "pruned {} stale env(s) and {} orphaned gc root(s)\n",
                report.removed_envs, report.removed_gcroots
            ))
        }
    }
}

/// Writes `text` to stdout. A reader that stops early (`malm versions x | head -1`) is fine.
fn write_out(text: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(err) if err.kind() != ErrorKind::BrokenPipe => {
            Err(err).context("failed to write to stdout")
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Prints the final output of a command that succeeded.
fn print_out(text: &str) -> Result<ExitCode> {
    write_out(text)?;
    Ok(ExitCode::SUCCESS)
}

fn current_dir() -> Result<PathBuf> {
    env::current_dir().context("failed to read current working directory")
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "maps clap --lib flag into PackageKind"
)]
fn kind(lib: bool) -> PackageKind {
    if lib {
        PackageKind::Library
    } else {
        PackageKind::Tool
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "maps clap --global flag into ConfigTarget"
)]
fn target(global: bool) -> ConfigTarget {
    if global {
        ConfigTarget::Global
    } else {
        ConfigTarget::Project
    }
}

fn resolve_target_config(engine: &Engine, cfg_target: ConfigTarget) -> Result<PathBuf> {
    match cfg_target {
        ConfigTarget::Global => Ok(engine.paths().global_config_file()),
        ConfigTarget::Project => {
            let cwd = current_dir()?;
            Ok(find_nearest_config(&cwd).unwrap_or_else(|| cwd.join(CONFIG_FILENAME)))
        }
    }
}

fn cmd_init() -> Result<ExitCode> {
    let dest = current_dir()?.join(CONFIG_FILENAME);
    let template = "\
# [settings]
# default_backend = \"nix\"
# auto_build = false

[tools]
# ripgrep = \"15.2\"
# node = \"22\"

[libraries]
# openssl = \"3.6\"
# pkg-config = \"latest\"

[env]
# RUST_LOG = \"info\"
";
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&dest)
        .map_err(|err| {
            if err.kind() == ErrorKind::AlreadyExists {
                anyhow::anyhow!("`{}` already exists", dest.display())
            } else {
                anyhow::Error::new(err).context(format!("failed to create `{}`", dest.display()))
            }
        })?;
    file.write_all(template.as_bytes())
        .with_context(|| format!("failed to write `{}`", dest.display()))?;
    print_out(&format!("created {}\n", dest.display()))
}

fn cmd_use(
    engine: &Engine,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let cfg_path = resolve_target_config(engine, cfg_target)?;
    let summary = engine.use_packages(
        &cfg_path,
        &current_dir()?,
        cfg_target,
        &parsed,
        pkg_kind,
        backend,
    )?;
    print_summary("ready", &summary)
}

fn cmd_remove(
    engine: &Engine,
    names: &[String],
    kind_filter: Option<PackageKind>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let cfg_path = resolve_target_config(engine, cfg_target)?;
    let summary =
        engine.remove_packages(&cfg_path, &current_dir()?, cfg_target, names, kind_filter)?;
    let unknown: Vec<&str> = names
        .iter()
        .filter(|name| !summary.removed.contains(name))
        .map(String::as_str)
        .collect();
    if !summary.removed.is_empty() {
        write_out(&format!("removed: {}\n", summary.removed.join(", ")))?;
    }
    if let Some(err) = summary.rebuild_error {
        eprintln!("malm: the remaining environment could not be rebuilt: {err}");
    }
    if !unknown.is_empty() {
        bail!(
            "not declared in `{}`: {}",
            cfg_path.display(),
            unknown.join(", ")
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_ephemeral(
    engine: &Engine,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cmd: Option<&[OsString]>,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let patch = engine.ephemeral_env(&parsed, pkg_kind, backend)?;
    if let Some(command_line) = cmd {
        let (program, args) = command_line
            .split_first()
            .context("missing command after `--`")?;
        Ok(run_with_patch(program, args, &patch))
    } else {
        let shell_bin = env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OsString::from("/bin/sh"));
        Ok(run_with_patch(&shell_bin, &[], &patch))
    }
}

fn cmd_search(engine: &Engine, backend: Option<&str>, query: &str) -> Result<ExitCode> {
    let hits = engine.search(backend, query)?;
    let mut out = String::new();
    for hit in hits.iter().take(25) {
        if hit.summary.is_empty() {
            writeln!(out, "{}", hit.name)?;
        } else {
            writeln!(out, "{:<28} {}", hit.name, hit.summary)?;
        }
    }
    print_out(&out)
}

fn cmd_hook_env(engine: &Engine, shell: Shell) -> Result<ExitCode> {
    // In a deleted directory no project applies, so let the hook revert whatever is active.
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let output = engine.hook_env(&cwd, shell, &current_env_map(), &|message| {
        eprintln!("{message}");
    })?;
    if let Some(notice) = output.notice {
        eprintln!("{notice}");
    }
    print_out(&output.script)
}

fn cmd_doctor(engine: &Engine) -> Result<ExitCode> {
    let report = engine.doctor(&current_dir()?, &current_env_map());
    let mut out = String::new();
    writeln!(out, "backends:   {}", report.backends.join(", "))?;
    writeln!(out, "auto_build: {}", report.auto_build)?;
    writeln!(out, "cached:     {}", report.cached)?;
    writeln!(
        out,
        "env_key:    {}",
        report.env_key.as_deref().unwrap_or("<none>")
    )?;
    let active = report.active_hash.as_deref().unwrap_or("<none>");
    if let Some(key) = active.strip_prefix(MISS_HASH_PREFIX) {
        writeln!(out, "active:     <unbuilt: {key}>")?;
    } else if let Some(key) = active.strip_prefix(FAILED_HASH_PREFIX) {
        writeln!(out, "active:     <failed: {key}>")?;
    } else if active.starts_with(EMPTY_HASH_PREFIX) {
        writeln!(out, "active:     <empty>")?;
    } else {
        writeln!(out, "active:     {active}")?;
    }
    if report.config_files.is_empty() {
        writeln!(out, "configs:    <none>")?;
    } else {
        writeln!(out, "configs:")?;
        for path in &report.config_files {
            writeln!(out, "  - {}", path.display())?;
        }
    }
    if let Some(ref err) = report.config_error {
        writeln!(out, "error:      {err}")?;
        write_out(&out)?;
        return Ok(ExitCode::FAILURE);
    }
    print_out(&out)
}

fn print_summary(verb: &str, summary: &malm_engine::InstallSummary) -> Result<ExitCode> {
    let mut out = String::new();
    for pkg in &summary.packages {
        writeln!(
            out,
            "  {} {}@{} ({})",
            pkg.kind.key_prefix(),
            pkg.name,
            pkg.resolved_version,
            pkg.backend
        )?;
    }
    writeln!(out, "{verb} ({})", short_key(&summary.env_key))?;
    print_out(&out)
}

fn parse_specs(raw: &[String]) -> Result<Vec<PackageSpec>> {
    raw.iter()
        .map(|s| PackageSpec::parse(s).map_err(anyhow::Error::from))
        .collect()
}

fn current_env_map() -> BTreeMap<String, String> {
    env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Runs `program` with `patch` applied on top of the current environment.
///
/// `__MALM_HASH` and `__MALM_DIFF` are inherited on purpose: they tell the hook in a subshell that
/// the project env is already active, so it doesn't prepend the project's tools over the requested
/// ones.
fn run_with_patch(program: &OsStr, args: &[OsString], patch: &EnvPatch) -> ExitCode {
    let mut env_map = current_env_map();
    let (mutations, _) = compute_transition(&env_map, None, Some(patch));
    apply_mutations(&mut env_map, &mutations);

    let mut command = Command::new(resolve_in_path(
        program,
        env_map.get("PATH").map(String::as_str),
    ));
    command.args(args);

    // Apply only delta mutations so unrelated non-UTF-8 host env vars are preserved intact.
    for mutation in &mutations {
        match mutation {
            EnvMutation::Set { key, value } => {
                command.env(key, value);
            }
            EnvMutation::Unset { key } => {
                command.env_remove(key);
            }
        }
    }

    match run_command(&mut command) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("malm: failed to run `{}`: {err}", program.display());
            // Same codes shells use, so callers can tell this apart from the program failing.
            ExitCode::from(if err.kind() == ErrorKind::NotFound {
                127
            } else {
                126
            })
        }
    }
}

/// Replaces malm with the command, so signals and exit statuses need no forwarding.
#[cfg(unix)]
fn run_command(command: &mut Command) -> io::Result<ExitCode> {
    use std::os::unix::process::CommandExt as _;
    Err(command.exec())
}

#[cfg(not(unix))]
fn run_command(command: &mut Command) -> io::Result<ExitCode> {
    let status = command.status()?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}

fn resolve_in_path(program: &OsStr, path_var: Option<&str>) -> PathBuf {
    if program.as_encoded_bytes().contains(&b'/') {
        return PathBuf::from(program);
    }
    path_var
        .unwrap_or_default()
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| is_executable_file(candidate))
        .unwrap_or_else(|| PathBuf::from(program))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn short_key(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}
