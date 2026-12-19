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
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use malm_backend::BackendRegistry;
use malm_backend_nix::NixBackend;
use malm_core::config::CONFIG_FILENAME;
use malm_core::env::{apply_mutations, compute_transition};
use malm_core::lockfile::PackageKind;
use malm_core::shell::{Shell, render_activate};
use malm_core::version::PackageSpec;
use malm_engine::Engine;
use malm_engine::paths::MalmPaths;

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
    /// Remove tools or libraries from `malm.toml` and `malm.lock`.
    Remove {
        /// Package names to remove.
        #[arg(required = true)]
        names: Vec<String>,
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

#[derive(Debug, Clone, Copy)]
enum ConfigScope {
    Local,
    Global,
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let paths = MalmPaths::discover();

    let mut registry = BackendRegistry::new();
    registry.register(Box::new(NixBackend::with_nixhub(&paths.cache_dir)));
    let engine = Engine::new(paths, registry);

    let cwd = env::current_dir().context("failed to read current working directory")?;

    match cli.command {
        Commands::Init => cmd_init(&cwd),
        Commands::Use {
            specs,
            lib,
            backend,
            global,
        } => {
            let kind = if lib {
                PackageKind::Library
            } else {
                PackageKind::Tool
            };
            let scope = if global {
                ConfigScope::Global
            } else {
                ConfigScope::Local
            };
            cmd_use(&engine, &cwd, &specs, kind, backend.as_deref(), scope)
        }
        Commands::Remove { names, global } => cmd_remove(&engine, &cwd, &names, scope(global)),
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
    reason = "maps clap --global flag into ConfigScope"
)]
fn scope(global: bool) -> ConfigScope {
    if global {
        ConfigScope::Global
    } else {
        ConfigScope::Local
    }
}

fn cmd_remove(
    engine: &Engine,
    cwd: &std::path::Path,
    names: &[String],
    cfg_scope: ConfigScope,
) -> Result<ExitCode> {
    let target = target_config_path(engine, cwd, cfg_scope);
    let removed = Engine::remove_packages(&target, names)?;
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
        spawn_with_patch(program, args, &patch)
    } else {
        let shell_bin = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        spawn_with_patch(&shell_bin, &[], &patch)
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

fn target_config_path(engine: &Engine, cwd: &std::path::Path, scope: ConfigScope) -> PathBuf {
    match scope {
        ConfigScope::Global => engine.paths().global_config_file(),
        ConfigScope::Local => cwd.join(CONFIG_FILENAME),
    }
}

fn cmd_init(cwd: &std::path::Path) -> Result<ExitCode> {
    let target = cwd.join(CONFIG_FILENAME);
    if target.exists() {
        bail!("`{}` already exists", target.display());
    }
    let template = "\
[settings]
default_backend = \"nix\"
auto_build = false

[tools]
# ripgrep = \"15.2\"
# node = \"22\"

[libraries]
# openssl = \"3.6\"
# pkg-config = \"latest\"

[env]
# RUST_LOG = \"info\"
";
    fs::write(&target, template)?;
    println!("created {}", target.display());
    Ok(ExitCode::SUCCESS)
}

fn cmd_use(
    engine: &Engine,
    cwd: &std::path::Path,
    specs: &[String],
    kind: PackageKind,
    backend: Option<&str>,
    scope: ConfigScope,
) -> Result<ExitCode> {
    let parsed = parse_specs(specs)?;
    let target = target_config_path(engine, cwd, scope);
    let summary = engine.use_packages(&target, cwd, &parsed, kind, backend)?;
    print_summary("ready", &summary);
    Ok(ExitCode::SUCCESS)
}

fn cmd_hook_env(engine: &Engine, cwd: &std::path::Path, shell: Shell) -> Result<ExitCode> {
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

fn cmd_doctor(engine: &Engine, cwd: &std::path::Path) -> Result<ExitCode> {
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
    env::vars().collect()
}

fn spawn_with_patch(
    program: &str,
    args: &[String],
    patch: &malm_core::env::EnvPatch,
) -> Result<ExitCode> {
    let mut env_map = current_env_map();
    let (mutations, _) = compute_transition(&env_map, None, Some(patch));
    apply_mutations(&mut env_map, &mutations);

    let mut command = Command::new(resolve_in_path(
        program,
        env_map.get("PATH").map(String::as_str),
    ));
    command.args(args).env_clear().envs(&env_map);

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
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(program)
}

fn short_key(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}
