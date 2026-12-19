//! `malm` CLI: fast, Nix-backed dev environment manager with pluggable backends.

#![forbid(unsafe_code)]
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI binary output"
)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use malm_backend::BackendRegistry;
use malm_backend_nix::NixBackend;
use malm_core::config::CONFIG_FILENAME;
use malm_core::env::{
    ENV_DIFF_VAR, ENV_HASH_VAR, EnvMutation, EnvPatch, apply_mutations, compute_transition,
};
use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::version::PackageSpec;
use malm_engine::discovery::find_nearest_config;
use malm_engine::paths::MalmPaths;
use malm_engine::{ConfigTarget, Engine};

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
        cmd: Vec<String>,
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
    /// Remove broken env cache entries and orphaned GC roots.
    Gc,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("malm: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let paths = MalmPaths::discover();

    // Lazily initialize backends so `hook-env` no-ops/cache-hits never construct HTTP/TLS clients.
    let engine = Engine::with_lazy_registry(paths, |cache_dir| {
        let mut registry = BackendRegistry::new();
        registry.register(Box::new(NixBackend::with_nixhub(cache_dir)));
        registry
    });

    let cwd = env::current_dir().context("failed to read current working directory")?;

    match cli.command {
        Commands::Init => cmd_init(&cwd),
        Commands::Use {
            specs,
            lib,
            backend,
            global,
        } => cmd_use(
            &engine,
            &cwd,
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
            cmd_remove(&engine, &cwd, &names, filter, target(global))
        }
        Commands::Install => {
            let summary = engine.install(&cwd)?;
            print_summary("installed", &summary);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Update { packages } => {
            let summary = engine.update(&cwd, &packages)?;
            print_summary("updated", &summary);
            Ok(ExitCode::SUCCESS)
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
            for v in engine.versions(backend.as_deref(), &package)? {
                println!("{v}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Activate { shell } => {
            let exe = env::current_exe()
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
                .unwrap_or_else(|| "malm".to_owned());
            print!("{}", render_activate(shell, &exe));
            Ok(ExitCode::SUCCESS)
        }
        Commands::HookEnv { shell } => cmd_hook_env(&engine, &cwd, shell),
        Commands::Doctor => cmd_doctor(&engine, &cwd),
        Commands::Cache {
            action: CacheAction::Gc,
        } => {
            let report = engine.cache_gc()?;
            println!(
                "pruned {} stale env(s) and {} orphaned gc root(s)",
                report.removed_envs, report.removed_gcroots
            );
            Ok(ExitCode::SUCCESS)
        }
    }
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

fn resolve_target_config(engine: &Engine, cwd: &Path, cfg_target: ConfigTarget) -> PathBuf {
    match cfg_target {
        ConfigTarget::Global => engine.paths().global_config_file(),
        ConfigTarget::Project => {
            find_nearest_config(cwd).unwrap_or_else(|| cwd.join(CONFIG_FILENAME))
        }
    }
}

fn cmd_init(cwd: &Path) -> Result<ExitCode> {
    let dest = cwd.join(CONFIG_FILENAME);
    if dest.exists() {
        bail!("`{}` already exists", dest.display());
    }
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
    fs::write(&dest, template)?;
    println!("created {}", dest.display());
    Ok(ExitCode::SUCCESS)
}

fn cmd_use(
    engine: &Engine,
    cwd: &Path,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let cfg_path = resolve_target_config(engine, cwd, cfg_target);
    let summary = engine.use_packages(&cfg_path, cfg_target, &parsed, pkg_kind, backend)?;
    print_summary("ready", &summary);
    Ok(ExitCode::SUCCESS)
}

fn cmd_remove(
    engine: &Engine,
    cwd: &Path,
    names: &[String],
    kind_filter: Option<PackageKind>,
    cfg_target: ConfigTarget,
) -> Result<ExitCode> {
    let cfg_path = resolve_target_config(engine, cwd, cfg_target);
    let removed = engine.remove_packages(&cfg_path, cfg_target, names, kind_filter)?;
    if removed.is_empty() {
        println!("no matching packages found");
    } else {
        println!("removed: {}", removed.join(", "));
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_ephemeral(
    engine: &Engine,
    specs: &[String],
    pkg_kind: PackageKind,
    backend: Option<&str>,
    cmd: Option<&[String]>,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let patch = engine.ephemeral_env(&parsed, pkg_kind, backend)?;
    if let Some(command_line) = cmd {
        let (program, args) = command_line
            .split_first()
            .context("missing command after `--`")?;
        spawn_with_patch(program, args, &patch, SpawnMode::OneShot)
    } else {
        let shell_bin = env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        spawn_with_patch(&shell_bin, &[], &patch, SpawnMode::InteractiveShell)
    }
}

fn cmd_search(engine: &Engine, backend: Option<&str>, query: &str) -> Result<ExitCode> {
    let hits = engine.search(backend, query)?;
    for hit in hits.iter().take(25) {
        if hit.summary.is_empty() {
            println!("{}", hit.name);
        } else {
            println!("{:<28} {}", hit.name, hit.summary);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_hook_env(engine: &Engine, cwd: &Path, shell: Shell) -> Result<ExitCode> {
    let current_env = current_env_map();
    let output = engine.hook_env(cwd, shell, &current_env)?;
    if let Some(notice) = output.notice {
        eprintln!("{notice}");
    }
    if !output.script.is_empty() {
        print!("{}", output.script);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_doctor(engine: &Engine, cwd: &Path) -> Result<ExitCode> {
    let current_env = current_env_map();
    let report = engine.doctor(cwd, &current_env)?;
    println!("backends:   {}", report.backends.join(", "));
    println!("auto_build: {}", report.auto_build);
    println!("cached:     {}", report.cached);
    println!(
        "env_key:    {}",
        report.env_key.as_deref().unwrap_or("<none>")
    );
    println!(
        "active:     {}",
        report.active_hash.as_deref().unwrap_or("<none>")
    );
    if report.config_files.is_empty() {
        println!("configs:    <none>");
    } else {
        println!("configs:");
        for path in &report.config_files {
            println!("  - {}", path.display());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_summary(verb: &str, summary: &malm_engine::InstallSummary) {
    for pkg in &summary.packages {
        println!(
            "  {} {}@{} ({})",
            pkg.kind.key_prefix(),
            pkg.name,
            pkg.resolved_version,
            pkg.backend
        );
    }
    println!("{verb} ({})", short_key(&summary.env_key));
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnMode {
    OneShot,
    InteractiveShell,
}

fn spawn_with_patch(
    program: &str,
    args: &[String],
    patch: &EnvPatch,
    mode: SpawnMode,
) -> Result<ExitCode> {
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

    if mode == SpawnMode::InteractiveShell {
        command.env_remove(ENV_HASH_VAR);
        command.env_remove(ENV_DIFF_VAR);
    }

    let status = command
        .status()
        .with_context(|| format!("failed to spawn `{program}`"))?;

    let code = status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from);
    Ok(code)
}

fn resolve_in_path(program: &str, path_var: Option<&str>) -> PathBuf {
    if program.contains('/') {
        return PathBuf::from(program);
    }
    if let Some(path_str) = path_var {
        for dir in path_str.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join(program);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    PathBuf::from(program)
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
